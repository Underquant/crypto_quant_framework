//! End-to-end tests for the `ipc-bench` binary.
//!
//! Each test runs the real binary, parses its single-line JSON report from
//! stdout and asserts the transport invariants (no silent loss, observable
//! drops, latency percentiles ordered, RSS present).

use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_ipc-bench");

/// Benchmarks measure scheduling-sensitive cross-process transports; run one
/// benchmark invocation at a time so parallel test threads do not oversubscribe
/// the machine and manufacture transport drops.
static BENCH_LOCK: Mutex<()> = Mutex::new(());

fn run_bench(args: &[&str]) -> Value {
    let _guard = BENCH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let output = Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn ipc-bench");
    assert!(
        output.status.success(),
        "ipc-bench {args:?} failed with {}; stdout: {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout must be UTF-8");
    let trimmed = stdout.trim();
    assert_eq!(
        trimmed.lines().count(),
        1,
        "stdout must be exactly one JSON object, got: {stdout:?}"
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|error| panic!("invalid JSON {trimmed:?}: {error}"))
}

fn u64_field(value: &Value, name: &str) -> u64 {
    value
        .get(name)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("missing u64 field `{name}` in {value}"))
}

fn f64_field(value: &Value, name: &str) -> f64 {
    value
        .get(name)
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("missing f64 field `{name}` in {value}"))
}

fn assert_latency_valid(report: &Value, expected_count: u64) {
    let latency = &report["latency_ns"];
    assert_eq!(
        u64_field(latency, "count"),
        expected_count,
        "latency_ns.count must equal received events"
    );
    let min = u64_field(latency, "min_ns");
    let mean = f64_field(latency, "mean_ns");
    let p50 = u64_field(latency, "p50_ns");
    let p95 = u64_field(latency, "p95_ns");
    let p99 = u64_field(latency, "p99_ns");
    let p999 = u64_field(latency, "p999_ns");
    let max = u64_field(latency, "max_ns");
    assert!(
        min <= p50 && p50 <= p95 && p95 <= p99 && p99 <= p999 && p999 <= max,
        "percentiles must be ordered: min={min} p50={p50} p95={p95} p99={p99} p999={p999} max={max}"
    );
    assert!(
        mean >= min as f64 && mean <= max as f64,
        "mean {mean} must lie within [{min}, {max}]"
    );
}

fn assert_rss_fields(report: &Value) {
    let producer_rss = u64_field(report, "producer_rss_kb");
    let consumer_rss = u64_field(report, "consumer_rss_kb");
    assert!(
        report.get("rss_kb_delta").and_then(Value::as_i64).is_some(),
        "rss_kb_delta must be a signed integer"
    );
    u64_field(report, "producer_rss_before_kb");
    u64_field(report, "consumer_rss_before_kb");
    assert!(producer_rss > 0, "producer_rss_kb must be > 0");
    assert!(consumer_rss > 0, "consumer_rss_kb must be > 0");
}

fn assert_core_roundtrip(report: &Value, transport: &str, events: u64) {
    assert_eq!(report["mode"], "two_process");
    assert_eq!(report["transport"], transport);
    assert_eq!(report["payload"], "trade");
    assert_eq!(u64_field(report, "events_requested"), events);
    assert_eq!(u64_field(report, "delivered"), events);
    assert_eq!(u64_field(report, "dropped"), 0);
    assert_eq!(u64_field(report, "publish_errors"), 0);
    assert_eq!(u64_field(report, "received"), events);
    assert_eq!(u64_field(report, "missing_events"), 0);
    assert_eq!(u64_field(report, "transport_gaps"), 0);
    assert_eq!(u64_field(report, "decode_errors"), 0);
    assert_eq!(u64_field(report, "transport_errors"), 0);
    assert!(u64_field(report, "bytes_published") > 0);
    assert!(u64_field(report, "bytes_received") > 0);
    assert!(u64_field(report, "elapsed_ms") > 0);
    assert!(f64_field(report, "throughput_events_per_sec") > 0.0);
    assert_latency_valid(report, events);
    assert_rss_fields(report);
}

// 1. Shared memory two-process roundtrip.
#[test]
fn shm_two_process_roundtrip() {
    let report = run_bench(&[
        "run",
        "--transport",
        "shm",
        "--events",
        "200",
        "--capacity",
        "256",
        "--max-frame-bytes",
        "8192",
        "--payload",
        "trade",
        "--timeout-secs",
        "10",
    ]);
    assert_core_roundtrip(&report, "shm", 200);
    assert_eq!(u64_field(&report, "capacity"), 256);
    assert_eq!(u64_field(&report, "max_frame_bytes"), 8192);
    assert_eq!(u64_field(&report, "snapshot_levels"), 20);
    let endpoint = report["endpoint"].as_str().expect("endpoint string");
    assert!(
        endpoint.starts_with("quant_ipc_bench_"),
        "unexpected shm endpoint {endpoint}"
    );
}

// 2. UDS two-process roundtrip.
#[test]
fn uds_two_process_roundtrip() {
    let report = run_bench(&[
        "run",
        "--transport",
        "uds",
        "--events",
        "200",
        "--capacity",
        "256",
        "--max-frame-bytes",
        "8192",
        "--payload",
        "trade",
        "--timeout-secs",
        "10",
    ]);
    assert_core_roundtrip(&report, "uds", 200);
    let endpoint = report["endpoint"].as_str().expect("endpoint string");
    assert!(
        endpoint.starts_with("/tmp/qipc_b_") && endpoint.ends_with(".sock"),
        "unexpected uds endpoint {endpoint}"
    );
    assert!(
        !Path::new(endpoint).exists(),
        "uds socket file must be cleaned up: {endpoint}"
    );
}

// 3. In-process ring roundtrip.
#[test]
fn ring_in_process_roundtrip() {
    let report = run_bench(&[
        "run",
        "--transport",
        "ring",
        "--events",
        "500",
        "--capacity",
        "64",
        "--max-frame-bytes",
        "8192",
        "--payload",
        "trade",
        "--timeout-secs",
        "10",
    ]);
    assert_eq!(report["mode"], "in_process");
    assert_eq!(report["transport"], "ring");
    assert_eq!(report["payload"], "trade");
    assert_eq!(u64_field(&report, "events_requested"), 500);
    assert_eq!(u64_field(&report, "capacity"), 64);
    assert_eq!(u64_field(&report, "delivered"), 500);
    assert_eq!(u64_field(&report, "dropped"), 0);
    assert_eq!(u64_field(&report, "publish_errors"), 0);
    assert_eq!(u64_field(&report, "received"), 500);
    assert_eq!(u64_field(&report, "missing_events"), 0);
    assert_eq!(u64_field(&report, "transport_gaps"), 0);
    assert_eq!(u64_field(&report, "decode_errors"), 0);
    assert_eq!(u64_field(&report, "transport_errors"), 0);
    // Ring is zero-copy: the transport itself reports no encoded bytes.
    assert_eq!(u64_field(&report, "bytes_published"), 0);
    assert_eq!(u64_field(&report, "bytes_received"), 0);
    assert!(u64_field(&report, "elapsed_ms") > 0);
    assert!(f64_field(&report, "throughput_events_per_sec") > 0.0);
    assert_latency_valid(&report, 500);
    assert_rss_fields(&report);
}

// 4. Shared memory drops are counted by the producer and observable by the
//    consumer (no silent loss), while every delivered event is consumed.
#[test]
fn shm_drops_are_counted_and_observable() {
    for attempt in 0..3 {
        let report = run_bench(&[
            "run",
            "--transport",
            "shm",
            "--events",
            "200",
            "--capacity",
            "2",
            "--max-frame-bytes",
            "4096",
            "--payload",
            "trade",
            "--consumer-delay-us",
            "500",
            "--timeout-secs",
            "10",
        ]);
        assert_eq!(report["mode"], "two_process", "attempt {attempt}");
        assert_eq!(report["transport"], "shm", "attempt {attempt}");
        let delivered = u64_field(&report, "delivered");
        let dropped = u64_field(&report, "dropped");
        let received = u64_field(&report, "received");
        let publish_errors = u64_field(&report, "publish_errors");
        assert_eq!(publish_errors, 0, "attempt {attempt}");
        assert!(
            dropped > 0,
            "attempt {attempt}: expected drops, got {report}"
        );
        assert_eq!(
            delivered + dropped + publish_errors,
            200,
            "attempt {attempt}: every publish attempt is either delivered or dropped"
        );
        assert_eq!(
            received, delivered,
            "attempt {attempt}: every delivered event must be consumed"
        );
        let missing_events = u64_field(&report, "missing_events");
        let transport_gaps = u64_field(&report, "transport_gaps");
        assert!(
            missing_events > 0,
            "attempt {attempt}: drops must surface as missing sequence numbers"
        );
        assert!(
            transport_gaps >= 1,
            "attempt {attempt}: drops must surface as at least one transport gap"
        );
        assert!(
            missing_events <= dropped,
            "attempt {attempt}: observed gaps cannot exceed producer drops"
        );
        assert_eq!(u64_field(&report, "decode_errors"), 0, "attempt {attempt}");
        assert_eq!(
            u64_field(&report, "transport_errors"),
            0,
            "attempt {attempt}"
        );
        assert_latency_valid(&report, received);
    }
}

// 5. Snapshot payload smoke test: in-process ring with 20 levels per side
//    (ring is zero-copy, so its byte counters are 0), plus a cross-process
//    snapshot roundtrip that verifies the encoded bytes actually flow.
#[test]
fn snapshot_payload_smoke() {
    let report = run_bench(&[
        "run",
        "--transport",
        "ring",
        "--events",
        "50",
        "--payload",
        "snapshot",
        "--snapshot-levels",
        "20",
        "--capacity",
        "16",
        "--max-frame-bytes",
        "16384",
        "--timeout-secs",
        "10",
    ]);
    assert_eq!(report["mode"], "in_process");
    assert_eq!(report["transport"], "ring");
    assert_eq!(report["payload"], "snapshot");
    assert_eq!(u64_field(&report, "snapshot_levels"), 20);
    assert_eq!(u64_field(&report, "events_requested"), 50);
    assert_eq!(u64_field(&report, "delivered"), 50);
    assert_eq!(u64_field(&report, "dropped"), 0);
    assert_eq!(u64_field(&report, "publish_errors"), 0);
    assert_eq!(u64_field(&report, "received"), 50);
    assert_eq!(u64_field(&report, "missing_events"), 0);
    assert_eq!(u64_field(&report, "transport_errors"), 0);
    assert_latency_valid(&report, 50);

    // Cross-process snapshot roundtrip over shm: encoded bytes are non-zero
    // and a 20-level snapshot frame is larger than a trade frame (~485 B).
    let shm = run_bench(&[
        "run",
        "--transport",
        "shm",
        "--events",
        "50",
        "--payload",
        "snapshot",
        "--snapshot-levels",
        "20",
        "--capacity",
        "16",
        "--max-frame-bytes",
        "16384",
        "--timeout-secs",
        "10",
    ]);
    assert_eq!(shm["mode"], "two_process");
    assert_eq!(shm["payload"], "snapshot");
    assert_eq!(u64_field(&shm, "delivered"), 50);
    assert_eq!(u64_field(&shm, "dropped"), 0);
    assert_eq!(u64_field(&shm, "received"), 50);
    assert_eq!(u64_field(&shm, "publish_errors"), 0);
    assert_eq!(u64_field(&shm, "missing_events"), 0);
    let bytes_received = u64_field(&shm, "bytes_received");
    assert!(
        bytes_received > 50 * 1_000,
        "20-level snapshot frames must carry real payload bytes, got {bytes_received}"
    );
    assert_latency_valid(&shm, 50);
}
