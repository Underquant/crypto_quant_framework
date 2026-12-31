//! `ipc-bench` — benchmark CLI for the `quant-ipc` transports.
//!
//! Subcommands:
//!
//! - `run`: orchestrates a benchmark. The ring transport runs entirely
//!   in-process (one consumer thread); shared memory and UDS run as two real
//!   child processes of this same executable (`producer` and `consumer`).
//! - `producer` / `consumer`: single-role child processes used by `run` and
//!   also runnable by hand.
//!
//! Machine-readable contract: `run`, `producer` and `consumer` print exactly
//! one JSON object to stdout. Diagnostics go to stderr only.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand, ValueEnum};
use quant_core::{InstrumentId, MarketType, VenueId};
use quant_events::{
    EventEnvelope, EventTimestamps, MarketEvent, OrderBookLevel, OrderBookSnapshot, Price,
    Quantity, TickSide, TradeTick,
};
use quant_ipc::{
    envelope_from_event, IpcError, PublishOutcome, ReceivedEvent, RingTransport, ShmTransport,
    Transport, TransportConfig, TransportKind, TransportMetrics, TransportPublisher,
    TransportSubscriber, UdsTransport,
};
use serde::{Deserialize, Serialize};

/// Poll interval passed to `recv_timeout` once the consumer is idle.
const RECV_POLL: Duration = Duration::from_millis(50);
/// How long the consumer spins with `yield_now` while idle before falling
/// back to blocking `recv_timeout` (covers producer process startup bursts).
const IDLE_SPIN_WINDOW: Duration = Duration::from_millis(250);
/// Warm-up delay after starting the in-process ring consumer thread so it is
/// actively polling before the producer starts its timed publish loop.
const RING_CONSUMER_WARMUP: Duration = Duration::from_millis(2);
/// Warm-up delay after creating a publisher so lazily started transport
/// threads (the UDS writer thread) are scheduled before the timed publish loop.
const PRODUCER_WARMUP: Duration = Duration::from_millis(5);
/// Grace period after the done-file appears while waiting for UDS `Closed`.
const UDS_DONE_GRACE: Duration = Duration::from_secs(2);
/// Flush timeout passed to `TransportPublisher::flush` by the producer.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval used while waiting for child processes / ready files.
const CHILD_POLL: Duration = Duration::from_millis(2);

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Parser)]
#[command(
    name = "ipc-bench",
    version,
    about = "Benchmark quant-ipc transports (ring, shm, uds)"
)]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Run a benchmark (in-process for ring, two child processes for shm/uds)
    Run(RunArgs),
    /// Producer role (used by `run` for shm/uds; prints ProducerReport JSON)
    Producer(ProducerArgs),
    /// Consumer role (used by `run` for shm/uds; prints ConsumerReport JSON)
    Consumer(ConsumerArgs),
}

#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    common: CommonOpts,
}

#[derive(Debug, Args)]
struct ProducerArgs {
    #[command(flatten)]
    common: CommonOpts,
}

#[derive(Debug, Args)]
struct ConsumerArgs {
    #[command(flatten)]
    common: CommonOpts,
}

/// Transport selector for the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum TransportChoice {
    Ring,
    Shm,
    Uds,
}

impl TransportChoice {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ring => "ring",
            Self::Shm => "shm",
            Self::Uds => "uds",
        }
    }
}

/// Payload selector for the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum PayloadChoice {
    Trade,
    Snapshot,
}

impl PayloadChoice {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Trade => "trade",
            Self::Snapshot => "snapshot",
        }
    }
}

/// Options shared by `run`, `producer` and `consumer`.
#[derive(Debug, Args)]
struct CommonOpts {
    /// Transport backend to benchmark
    #[arg(long, value_enum)]
    transport: TransportChoice,
    /// Number of publish attempts
    #[arg(long, default_value_t = 100_000)]
    events: u64,
    /// Transport queue capacity (events)
    #[arg(long, default_value_t = 512)]
    capacity: usize,
    /// Maximum encoded payload bytes per frame
    #[arg(long, default_value_t = 65_536)]
    max_frame_bytes: usize,
    /// Event payload to publish
    #[arg(long, value_enum, default_value = "trade")]
    payload: PayloadChoice,
    /// Order book levels per side for `snapshot` payloads
    #[arg(long, default_value_t = 20)]
    snapshot_levels: usize,
    /// Transport endpoint (auto-generated for `run`; required for producer/consumer)
    #[arg(long)]
    endpoint: Option<String>,
    /// Consumer creates this file once transport + subscriber exist
    #[arg(long)]
    ready_file: Option<PathBuf>,
    /// Producer creates this file after all publishes and `flush()`
    #[arg(long)]
    done_file: Option<PathBuf>,
    /// Write this role's JSON report to this file as well as stdout
    #[arg(long)]
    report_file: Option<PathBuf>,
    /// Consumer sleeps this many microseconds per received event (backpressure tests)
    #[arg(long, default_value_t = 0)]
    consumer_delay_us: u64,
    /// Hard deadline (seconds) for consumer waits and orchestrator child waits
    #[arg(long, default_value_t = 30)]
    timeout_secs: u64,
}

fn main() {
    let cli = Cli::parse();
    if let Err(error) = dispatch(cli) {
        eprintln!("ipc-bench error: {error}");
        std::process::exit(1);
    }
}

fn dispatch(cli: Cli) -> Result<(), String> {
    match cli.command {
        CliCommand::Run(args) => run_command(&args.common),
        CliCommand::Producer(args) => producer_command(&args.common),
        CliCommand::Consumer(args) => consumer_command(&args.common),
    }
}

fn emit<T: Serialize>(report: &T, report_file: Option<&Path>) -> Result<(), String> {
    let json = serde_json::to_string(report)
        .map_err(|error| format!("failed to serialize report: {error}"))?;
    if let Some(path) = report_file {
        std::fs::write(path, format!("{json}\n"))
            .map_err(|error| format!("failed to write report file {}: {error}", path.display()))?;
    }
    println!("{json}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Reports (JSON schema)
// ---------------------------------------------------------------------------

/// Nearest-rank latency statistics in nanoseconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct LatencyStats {
    count: u64,
    min_ns: u64,
    mean_ns: f64,
    p50_ns: u64,
    p95_ns: u64,
    p99_ns: u64,
    p999_ns: u64,
    max_ns: u64,
}

impl LatencyStats {
    fn from_samples(mut samples: Vec<u64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_unstable();
        let count = u64::try_from(samples.len()).unwrap_or(u64::MAX);
        let sum: u128 = samples.iter().map(|&value| u128::from(value)).sum();
        let mean_ns = sum as f64 / count as f64;
        let max_ns = samples[samples.len() - 1];
        Self {
            count,
            min_ns: samples[0],
            mean_ns,
            p50_ns: percentile(&samples, 50, 100),
            p95_ns: percentile(&samples, 95, 100),
            p99_ns: percentile(&samples, 99, 100),
            p999_ns: percentile(&samples, 999, 1000),
            max_ns,
        }
    }
}

/// Nearest-rank percentile: `index = ceil(numerator / denominator * n) - 1`,
/// clamped into `sorted`. `sorted` must be non-empty and ascending.
fn percentile(sorted: &[u64], numerator: u128, denominator: u128) -> u64 {
    let n = sorted.len() as u128;
    let rank = (numerator * n).div_ceil(denominator).max(1);
    let index = usize::try_from(rank - 1).unwrap_or(0).min(sorted.len() - 1);
    sorted[index]
}

/// Report printed by the `producer` subcommand.
#[derive(Debug, Serialize, Deserialize)]
struct ProducerReport {
    role: String,
    transport: String,
    events_attempted: u64,
    delivered: u64,
    dropped: u64,
    publish_errors: u64,
    bytes_published: u64,
    metrics: TransportMetrics,
    elapsed_ms: u64,
    rss_kb_before: u64,
    rss_kb_after: u64,
    first_error: Option<String>,
}

/// Report printed by the `consumer` subcommand.
#[derive(Debug, Serialize, Deserialize)]
struct ConsumerReport {
    role: String,
    transport: String,
    events_requested: u64,
    received: u64,
    missing_events: u64,
    transport_gaps: u64,
    decode_errors: u64,
    transport_errors: u64,
    bytes_received: u64,
    metrics: TransportMetrics,
    elapsed_ms: u64,
    latency_ns: LatencyStats,
    rss_kb_before: u64,
    rss_kb_after: u64,
    first_error: Option<String>,
}

/// Merged report printed by the `run` subcommand.
#[derive(Debug, Serialize, Deserialize)]
struct BenchReport {
    transport: String,
    mode: String,
    events_requested: u64,
    capacity: usize,
    max_frame_bytes: usize,
    payload: String,
    snapshot_levels: usize,
    delivered: u64,
    dropped: u64,
    publish_errors: u64,
    received: u64,
    missing_events: u64,
    transport_gaps: u64,
    decode_errors: u64,
    transport_errors: u64,
    bytes_published: u64,
    bytes_received: u64,
    elapsed_ms: u64,
    throughput_events_per_sec: f64,
    latency_ns: LatencyStats,
    producer_rss_kb: u64,
    consumer_rss_kb: u64,
    rss_kb_delta: i64,
    endpoint: String,
    producer_rss_before_kb: u64,
    consumer_rss_before_kb: u64,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn transport_config(common: &CommonOpts) -> Result<TransportConfig, String> {
    TransportConfig::new(common.capacity, common.max_frame_bytes)
        .map_err(|error| format!("invalid transport config: {error}"))
}

fn elapsed_ms_since(started: Instant) -> u64 {
    let millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    // Clamp to at least 1 ms so throughput is always finite and `elapsed_ms > 0`.
    millis.max(1)
}

fn throughput_events_per_sec(received: u64, elapsed_ms: u64) -> f64 {
    if elapsed_ms == 0 {
        0.0
    } else {
        received as f64 / (elapsed_ms as f64 / 1000.0)
    }
}

fn rss_delta(after: u64, before: u64) -> i64 {
    let after = i64::try_from(after).unwrap_or(i64::MAX);
    let before = i64::try_from(before).unwrap_or(i64::MAX);
    after.saturating_sub(before)
}

/// Current process resident set size in KiB via the safe `memory-stats` crate.
///
/// Returns `None` when the platform query is unavailable.
fn current_rss_kb() -> Option<u64> {
    memory_stats::memory_stats().map(|stats| u64::try_from(stats.physical_mem / 1024).unwrap_or(0))
}

fn unique_suffix() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Event payload construction
// ---------------------------------------------------------------------------

fn symbol() -> Result<InstrumentId, String> {
    let venue = VenueId::new("binance").map_err(|error| format!("invalid venue: {error}"))?;
    InstrumentId::new(venue, "BTC", "USDT", MarketType::LinearPerpetual, "BTCUSDT")
        .map_err(|error| format!("invalid symbol: {error}"))
}

fn price_from_cents(cents: u64) -> Result<Price, String> {
    let text = format!("{}.{:02}", cents / 100, cents % 100);
    Price::from_str_exact(&text).map_err(|error| format!("invalid price {text}: {error}"))
}

fn quantity_from_cents(cents: u64) -> Result<Quantity, String> {
    let text = format!("{}.{:02}", cents / 100, cents % 100);
    Quantity::from_str_exact(&text).map_err(|error| format!("invalid quantity {text}: {error}"))
}

fn snapshot_levels(count: usize) -> Result<(Vec<OrderBookLevel>, Vec<OrderBookLevel>), String> {
    let mut bids = Vec::with_capacity(count);
    let mut asks = Vec::with_capacity(count);
    for index in 0..count {
        let level = u64::try_from(index)
            .map_err(|_| "snapshot-levels is too large for this platform".to_owned())?;
        // bids: 42000.00 - i, asks: 42001.00 + i, quantity: 1.00 + i * 0.01 (cents).
        let bid_cents = 4_200_000u64
            .checked_sub(level)
            .filter(|cents| *cents > 0)
            .ok_or_else(|| {
                "snapshot-levels is too large (bid price would be non-positive)".to_owned()
            })?;
        let ask_cents = 4_200_100u64
            .checked_add(level)
            .ok_or_else(|| "snapshot-levels is too large".to_owned())?;
        let quantity_cents = 100u64
            .checked_add(level)
            .ok_or_else(|| "snapshot-levels is too large".to_owned())?;
        bids.push(OrderBookLevel::new(
            price_from_cents(bid_cents)?,
            quantity_from_cents(quantity_cents)?,
        ));
        asks.push(OrderBookLevel::new(
            price_from_cents(ask_cents)?,
            quantity_from_cents(quantity_cents)?,
        ));
    }
    Ok((bids, asks))
}

/// Build the single valid envelope that is cloned for every publish attempt.
fn build_envelope(
    payload: PayloadChoice,
    snapshot_level_count: usize,
) -> Result<EventEnvelope, String> {
    let symbol = symbol()?;
    let timestamps = EventTimestamps::from_exchange_ms(1_700_000_000_000)
        .map_err(|error| format!("invalid timestamps: {error}"))?;
    let event = match payload {
        PayloadChoice::Trade => {
            let price = Price::from_str_exact("42000.50")
                .map_err(|error| format!("invalid price: {error}"))?;
            let quantity = Quantity::from_str_exact("0.0123")
                .map_err(|error| format!("invalid quantity: {error}"))?;
            MarketEvent::TradeTick(TradeTick {
                symbol,
                timestamp: timestamps,
                price,
                quantity,
                side: TickSide::Buy,
                trade_id: "1234567890".to_owned(),
            })
        }
        PayloadChoice::Snapshot => {
            let (bids, asks) = snapshot_levels(snapshot_level_count)?;
            let snapshot = OrderBookSnapshot::new(symbol, timestamps, bids, asks, Some(1))
                .map_err(|error| format!("invalid snapshot: {error}"))?;
            MarketEvent::OrderBookSnapshot(snapshot)
        }
    };
    envelope_from_event(1, event).map_err(|error| format!("failed to build envelope: {error}"))
}

// ---------------------------------------------------------------------------
// Producer logic
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct PublishCounts {
    attempted: u64,
    delivered: u64,
    dropped: u64,
    publish_errors: u64,
    first_error: Option<String>,
}

fn attempt_publish(
    publisher: &mut dyn TransportPublisher,
    base: &EventEnvelope,
    counts: &mut PublishCounts,
) -> bool {
    counts.attempted += 1;
    match publisher.publish(base.clone()) {
        Ok(PublishOutcome::Delivered) => {
            counts.delivered += 1;
            true
        }
        Ok(PublishOutcome::Dropped(_reason)) => {
            counts.dropped += 1;
            true
        }
        Err(error) => {
            // Includes `IpcError::Closed`: count it and stop publishing.
            counts.publish_errors += 1;
            if counts.first_error.is_none() {
                counts.first_error = Some(error.to_string());
            }
            false
        }
    }
}

/// Publish every event as fast as possible, relying on the transport's own
/// bounded queue to drop and report overflow.
fn publish_all(
    publisher: &mut dyn TransportPublisher,
    base: &EventEnvelope,
    events: u64,
) -> PublishCounts {
    let mut counts = PublishCounts::default();
    for _ in 0..events {
        if !attempt_publish(publisher, base, &mut counts) {
            break;
        }
    }
    counts
}

/// Publish all events while keeping the in-process ring below `threshold`
/// occupied slots (observed through the transport's shared metrics).
///
/// The ring is zero-copy and both endpoints run in one process on two threads;
/// without pacing, OS scheduling jitter can let the producer thread outrun the
/// consumer thread long enough to overflow the ring, producing drops that are
/// an artifact of the harness rather than of the transport. Yielding while
/// `published - received >= threshold` keeps a zero-drop in-process run
/// deterministic. Drops are instead exercised with `--consumer-delay-us > 0`,
/// which uses the unthrottled [`publish_all`] path.
fn publish_all_paced(
    publisher: &mut dyn TransportPublisher,
    transport: &RingTransport,
    base: &EventEnvelope,
    events: u64,
    threshold: usize,
) -> PublishCounts {
    let mut counts = PublishCounts::default();
    for _ in 0..events {
        loop {
            let metrics = transport.metrics();
            let occupied = metrics.published.saturating_sub(metrics.received);
            if occupied < threshold as u64 {
                break;
            }
            std::thread::yield_now();
        }
        if !attempt_publish(publisher, base, &mut counts) {
            break;
        }
    }
    counts
}

fn producer_command(common: &CommonOpts) -> Result<(), String> {
    let endpoint = common
        .endpoint
        .as_deref()
        .ok_or_else(|| "--endpoint is required for the producer role".to_owned())?;
    if common.transport == TransportChoice::Ring {
        return Err("--transport ring is in-process only; use the `run` subcommand".to_owned());
    }
    let report = run_producer(common, endpoint)?;
    emit(&report, common.report_file.as_deref())
}

fn run_producer(common: &CommonOpts, endpoint: &str) -> Result<ProducerReport, String> {
    let config = transport_config(common)?;
    let base = build_envelope(common.payload, common.snapshot_levels)?;
    let rss_before = current_rss_kb().unwrap_or(0);
    let transport_label = common.transport.as_str();

    let report = match common.transport {
        TransportChoice::Shm => {
            let mut transport = ShmTransport::new(endpoint, config)
                .map_err(|error| format!("shm producer setup failed: {error}"))?;
            let mut publisher = transport
                .publisher()
                .map_err(|error| format!("shm publisher failed: {error}"))?;
            std::thread::sleep(PRODUCER_WARMUP);
            run_producer_role(
                &mut publisher,
                &base,
                common.events,
                rss_before,
                transport_label,
            )?
        }
        TransportChoice::Uds => {
            let mut transport = UdsTransport::connect(endpoint, config)
                .map_err(|error| format!("uds producer connect failed for {endpoint}: {error}"))?;
            let mut publisher = transport
                .publisher()
                .map_err(|error| format!("uds publisher failed: {error}"))?;
            // Let the UDS writer thread block on its channel before publishing.
            std::thread::sleep(PRODUCER_WARMUP);
            run_producer_role(
                &mut publisher,
                &base,
                common.events,
                rss_before,
                transport_label,
            )?
        }
        TransportChoice::Ring => {
            return Err("--transport ring is in-process only; use `run`".to_owned());
        }
    };

    if let Some(done) = common.done_file.as_deref() {
        std::fs::write(done, b"done\n")
            .map_err(|error| format!("failed to create done file {}: {error}", done.display()))?;
    }
    Ok(report)
}

fn run_producer_role(
    publisher: &mut dyn TransportPublisher,
    base: &EventEnvelope,
    events: u64,
    rss_before: u64,
    transport: &str,
) -> Result<ProducerReport, String> {
    let started = Instant::now();
    let counts = publish_all(publisher, base, events);
    publisher
        .flush(FLUSH_TIMEOUT)
        .map_err(|error| format!("producer flush failed: {error}"))?;
    let elapsed_ms = elapsed_ms_since(started);
    let metrics = publisher.metrics();
    let rss_after = current_rss_kb().unwrap_or(0);
    Ok(ProducerReport {
        role: "producer".to_owned(),
        transport: transport.to_owned(),
        events_attempted: counts.attempted,
        delivered: counts.delivered,
        dropped: counts.dropped,
        publish_errors: counts.publish_errors,
        bytes_published: metrics.bytes_published,
        metrics,
        elapsed_ms,
        rss_kb_before: rss_before,
        rss_kb_after: rss_after,
        first_error: counts.first_error,
    })
}

// ---------------------------------------------------------------------------
// Consumer logic
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ConsumeStats {
    received: u64,
    missing_events: u64,
    transport_gaps: u64,
    transport_errors: u64,
    latencies: Vec<u64>,
    first_error: Option<String>,
    elapsed_ms: u64,
}

fn record_event(stats: &mut ConsumeStats, event: &ReceivedEvent) {
    if event.missing_before > 0 {
        stats.transport_gaps += 1;
        stats.missing_events += event.missing_before;
    }
    stats.latencies.push(event.latency_ns());
    stats.received += 1;
}

fn sleep_delay(delay: Duration) {
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
}

fn timeout_error(stats: &ConsumeStats, timeout: Duration) -> String {
    format!(
        "consumer timed out after {} ms (received {} events)",
        timeout.as_millis(),
        stats.received
    )
}

fn finish(stats: &mut ConsumeStats, started: Instant) -> ConsumeStats {
    stats.elapsed_ms = elapsed_ms_since(started);
    std::mem::take(stats)
}

/// Receive loop shared by the in-process ring consumer thread and the
/// standalone `consumer` role.
///
/// The hot path drains with non-blocking `try_recv()` so the consumer keeps up
/// with a fast producer. When the queue is empty it yields briefly and then
/// falls back to `recv_timeout(50ms)` to stay low-CPU while waiting (the
/// in-process ring consumer spins with yields only, because ring
/// `recv_timeout` polls at 50 us granularity).
///
/// Stop rules:
/// - `Err(IpcError::Closed)` -> normal stop.
/// - Any other `Err` -> `transport_errors += 1` and stop.
/// - Empty queue with a done-file present:
///   - shm: stop (one final `try_recv()` catches a late frame).
///   - uds: keep polling for `Closed` with a bounded 2 s grace.
///   - ring: ignored (ring reports `Closed` when the producer is dropped).
/// - Hard deadline `timeout`: returns an error.
fn consume_events(
    subscriber: &mut dyn TransportSubscriber,
    kind: TransportKind,
    done_file: Option<&Path>,
    delay_us: u64,
    timeout: Duration,
    block_when_idle: bool,
) -> Result<ConsumeStats, String> {
    let started = Instant::now();
    let deadline = started + timeout;
    let delay = Duration::from_micros(delay_us);
    let mut stats = ConsumeStats::default();
    let mut done_seen_at: Option<Instant> = None;
    let mut idle_since: Option<Instant> = None;

    loop {
        if Instant::now() >= deadline {
            return Err(timeout_error(&stats, timeout));
        }

        // 1. Drain phase: keep receiving non-blockingly until the queue empties.
        loop {
            match subscriber.try_recv() {
                Ok(Some(event)) => {
                    record_event(&mut stats, &event);
                    sleep_delay(delay);
                    idle_since = None;
                    if Instant::now() >= deadline {
                        return Err(timeout_error(&stats, timeout));
                    }
                }
                Ok(None) => break,
                Err(IpcError::Closed) => return Ok(finish(&mut stats, started)),
                Err(error) => {
                    stats.transport_errors += 1;
                    if stats.first_error.is_none() {
                        stats.first_error = Some(error.to_string());
                    }
                    return Ok(finish(&mut stats, started));
                }
            }
        }

        // 2. Queue empty: evaluate the done-file stop rules.
        if done_file.is_some_and(|path| path.exists()) {
            match kind {
                TransportKind::SharedMemory => match subscriber.try_recv() {
                    Ok(Some(event)) => {
                        record_event(&mut stats, &event);
                        sleep_delay(delay);
                        idle_since = None;
                        continue;
                    }
                    Ok(None) | Err(IpcError::Closed) => {
                        return Ok(finish(&mut stats, started));
                    }
                    Err(error) => {
                        stats.transport_errors += 1;
                        if stats.first_error.is_none() {
                            stats.first_error = Some(error.to_string());
                        }
                        return Ok(finish(&mut stats, started));
                    }
                },
                TransportKind::Uds => {
                    let seen = *done_seen_at.get_or_insert_with(Instant::now);
                    if seen.elapsed() >= UDS_DONE_GRACE {
                        return Ok(finish(&mut stats, started));
                    }
                }
                TransportKind::Ring => {}
            }
        }

        // 3. Wait for the next event: spin with yields while recently active,
        //    then block in `recv_timeout` to stay low-CPU during long idles.
        let idle = *idle_since.get_or_insert_with(Instant::now);
        if !block_when_idle || idle.elapsed() < IDLE_SPIN_WINDOW {
            std::thread::yield_now();
            continue;
        }
        match subscriber.recv_timeout(RECV_POLL) {
            Ok(Some(event)) => {
                record_event(&mut stats, &event);
                sleep_delay(delay);
                idle_since = None;
            }
            Ok(None) => {}
            Err(IpcError::Closed) => return Ok(finish(&mut stats, started)),
            Err(error) => {
                stats.transport_errors += 1;
                if stats.first_error.is_none() {
                    stats.first_error = Some(error.to_string());
                }
                return Ok(finish(&mut stats, started));
            }
        }
    }
}

fn consumer_command(common: &CommonOpts) -> Result<(), String> {
    let endpoint = common
        .endpoint
        .as_deref()
        .ok_or_else(|| "--endpoint is required for the consumer role".to_owned())?;
    if common.transport == TransportChoice::Ring {
        return Err("--transport ring is in-process only; use the `run` subcommand".to_owned());
    }
    let report = run_consumer(common, endpoint)?;
    emit(&report, common.report_file.as_deref())
}

fn create_ready_file(common: &CommonOpts) -> Result<(), String> {
    if let Some(path) = common.ready_file.as_deref() {
        std::fs::write(path, b"ready\n")
            .map_err(|error| format!("failed to create ready file {}: {error}", path.display()))?;
    }
    Ok(())
}

fn build_consumer_report(
    common: &CommonOpts,
    stats: ConsumeStats,
    metrics: TransportMetrics,
    rss_before: u64,
    rss_after: u64,
) -> ConsumerReport {
    ConsumerReport {
        role: "consumer".to_owned(),
        transport: common.transport.as_str().to_owned(),
        events_requested: common.events,
        received: stats.received,
        missing_events: stats.missing_events,
        transport_gaps: stats.transport_gaps,
        decode_errors: metrics.decode_errors,
        transport_errors: stats.transport_errors,
        bytes_received: metrics.bytes_received,
        metrics,
        elapsed_ms: stats.elapsed_ms,
        latency_ns: LatencyStats::from_samples(stats.latencies),
        rss_kb_before: rss_before,
        rss_kb_after: rss_after,
        first_error: stats.first_error,
    }
}

fn run_consumer(common: &CommonOpts, endpoint: &str) -> Result<ConsumerReport, String> {
    let config = transport_config(common)?;
    let rss_before = current_rss_kb().unwrap_or(0);
    let timeout = Duration::from_secs(common.timeout_secs);
    let done_file = common.done_file.as_deref();

    match common.transport {
        TransportChoice::Shm => {
            let mut transport = ShmTransport::new(endpoint, config)
                .map_err(|error| format!("shm consumer setup failed: {error}"))?;
            let mut subscriber = transport
                .subscriber()
                .map_err(|error| format!("shm subscriber failed: {error}"))?;
            // Subscriber exists before the ready file, so the producer can
            // never publish into a service without a subscriber.
            create_ready_file(common)?;
            let stats = consume_events(
                &mut subscriber,
                TransportKind::SharedMemory,
                done_file,
                common.consumer_delay_us,
                timeout,
                true,
            )?;
            let metrics = subscriber.metrics();
            let rss_after = current_rss_kb().unwrap_or(0);
            drop(subscriber);
            drop(transport);
            Ok(build_consumer_report(
                common, stats, metrics, rss_before, rss_after,
            ))
        }
        TransportChoice::Uds => {
            let mut transport = UdsTransport::bind(endpoint, config)
                .map_err(|error| format!("uds bind failed for {endpoint}: {error}"))?;
            let mut subscriber = transport
                .subscriber()
                .map_err(|error| format!("uds subscriber failed: {error}"))?;
            create_ready_file(common)?;
            let stats = consume_events(
                &mut subscriber,
                TransportKind::Uds,
                done_file,
                common.consumer_delay_us,
                timeout,
                true,
            )?;
            let metrics = subscriber.metrics();
            let rss_after = current_rss_kb().unwrap_or(0);
            drop(subscriber);
            // Dropping the bound transport unlinks the socket file.
            drop(transport);
            Ok(build_consumer_report(
                common, stats, metrics, rss_before, rss_after,
            ))
        }
        TransportChoice::Ring => {
            Err("--transport ring is in-process only; use the `run` subcommand".to_owned())
        }
    }
}

// ---------------------------------------------------------------------------
// `run`: in-process ring
// ---------------------------------------------------------------------------

fn run_ring_in_process(common: &CommonOpts) -> Result<BenchReport, String> {
    let config = transport_config(common)?;
    let base = build_envelope(common.payload, common.snapshot_levels)?;
    let timeout = Duration::from_secs(common.timeout_secs);
    let rss_before = current_rss_kb().unwrap_or(0);

    let mut transport =
        RingTransport::new(config).map_err(|error| format!("ring transport failed: {error}"))?;
    let mut subscriber = transport
        .subscriber()
        .map_err(|error| format!("ring subscriber failed: {error}"))?;
    let mut publisher = transport
        .publisher()
        .map_err(|error| format!("ring publisher failed: {error}"))?;

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let delay_us = common.consumer_delay_us;
    let consumer_thread = std::thread::Builder::new()
        .name("ipc-bench-ring-consumer".to_owned())
        .spawn(
            move || -> Result<(ConsumeStats, TransportMetrics), String> {
                let _ = started_tx.send(());
                let stats = consume_events(
                    &mut subscriber,
                    TransportKind::Ring,
                    None,
                    delay_us,
                    timeout,
                    false,
                )?;
                let metrics = subscriber.metrics();
                Ok((stats, metrics))
            },
        )
        .map_err(|error| format!("failed to spawn ring consumer thread: {error}"))?;
    started_rx
        .recv()
        .map_err(|_| "ring consumer thread exited before starting".to_owned())?;
    std::thread::sleep(RING_CONSUMER_WARMUP);

    let started = Instant::now();
    let counts = if common.consumer_delay_us == 0 {
        let threshold = (common.capacity / 2).max(1);
        publish_all_paced(&mut publisher, &transport, &base, common.events, threshold)
    } else {
        publish_all(&mut publisher, &base, common.events)
    };
    publisher
        .flush(FLUSH_TIMEOUT)
        .map_err(|error| format!("ring flush failed: {error}"))?;
    let producer_metrics = publisher.metrics();
    // Dropping the producer abandons the ring; the consumer drains buffered
    // events and then observes `IpcError::Closed`.
    drop(publisher);
    let (stats, consumer_metrics) = consumer_thread
        .join()
        .map_err(|_| "ring consumer thread panicked".to_owned())??;
    let elapsed_ms = elapsed_ms_since(started);
    let rss_after = current_rss_kb().unwrap_or(0);

    Ok(BenchReport {
        transport: common.transport.as_str().to_owned(),
        mode: "in_process".to_owned(),
        events_requested: common.events,
        capacity: common.capacity,
        max_frame_bytes: common.max_frame_bytes,
        payload: common.payload.as_str().to_owned(),
        snapshot_levels: common.snapshot_levels,
        delivered: counts.delivered,
        dropped: counts.dropped,
        publish_errors: counts.publish_errors,
        received: stats.received,
        missing_events: stats.missing_events,
        transport_gaps: stats.transport_gaps,
        decode_errors: consumer_metrics.decode_errors,
        transport_errors: stats.transport_errors,
        bytes_published: producer_metrics.bytes_published,
        bytes_received: consumer_metrics.bytes_received,
        elapsed_ms,
        throughput_events_per_sec: throughput_events_per_sec(stats.received, elapsed_ms),
        latency_ns: LatencyStats::from_samples(stats.latencies),
        // Single process: both roles report the process RSS after the run and
        // `rss_kb_delta` is process-after minus process-before.
        producer_rss_kb: rss_after,
        consumer_rss_kb: rss_after,
        rss_kb_delta: rss_delta(rss_after, rss_before),
        endpoint: "ring".to_owned(),
        producer_rss_before_kb: rss_before,
        consumer_rss_before_kb: rss_before,
    })
}

// ---------------------------------------------------------------------------
// `run`: two-process orchestration for shm / uds
// ---------------------------------------------------------------------------

fn role_args(
    common: &CommonOpts,
    endpoint: &str,
    report: &Path,
    ready: Option<&Path>,
    done: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "--transport".to_owned(),
        common.transport.as_str().to_owned(),
        "--events".to_owned(),
        common.events.to_string(),
        "--capacity".to_owned(),
        common.capacity.to_string(),
        "--max-frame-bytes".to_owned(),
        common.max_frame_bytes.to_string(),
        "--payload".to_owned(),
        common.payload.as_str().to_owned(),
        "--snapshot-levels".to_owned(),
        common.snapshot_levels.to_string(),
        "--endpoint".to_owned(),
        endpoint.to_owned(),
        "--report-file".to_owned(),
        report.to_string_lossy().into_owned(),
        "--consumer-delay-us".to_owned(),
        common.consumer_delay_us.to_string(),
        "--timeout-secs".to_owned(),
        common.timeout_secs.to_string(),
    ];
    if let Some(path) = ready {
        args.push("--ready-file".to_owned());
        args.push(path.to_string_lossy().into_owned());
    }
    if let Some(path) = done {
        args.push("--done-file".to_owned());
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn read_pipe<R: std::io::Read>(pipe: Option<R>) -> String {
    let mut text = String::new();
    if let Some(mut reader) = pipe {
        let _ = reader.read_to_string(&mut text);
    }
    text
}

struct ChildCapture {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// Child process handle that kills and reaps the child on drop unless it was
/// already waited for.
struct ChildHandle {
    role: &'static str,
    child: Child,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    reaped: bool,
}

impl ChildHandle {
    fn spawn(exe: &Path, role: &'static str, args: &[String]) -> Result<Self, String> {
        let mut child = Command::new(exe)
            .arg(role)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to spawn {role} child process: {error}"))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Ok(Self {
            role,
            child,
            stdout,
            stderr,
            reaped: false,
        })
    }

    fn take_output(&mut self, status: ExitStatus) -> ChildCapture {
        self.reaped = true;
        ChildCapture {
            status,
            stdout: read_pipe(self.stdout.take()),
            stderr: read_pipe(self.stderr.take()),
        }
    }

    /// Wait for the child to exit, killing it if `timeout` elapses.
    fn wait(mut self, timeout: Duration) -> Result<ChildCapture, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Ok(self.take_output(status)),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let pid = self.child.id();
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        self.reaped = true;
                        let stderr = read_pipe(self.stderr.take());
                        return Err(format!(
                            "{} child (pid {pid}) did not exit within {}s (killed); stderr: {}",
                            self.role,
                            timeout.as_secs(),
                            stderr.trim()
                        ));
                    }
                    std::thread::sleep(CHILD_POLL);
                }
                Err(error) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    self.reaped = true;
                    return Err(format!("failed to poll {} child: {error}", self.role));
                }
            }
        }
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

/// Removes the orchestrator temp directory (and an auto-generated UDS socket
/// path, if any) when dropped, including on error paths.
struct Cleanup {
    dir: PathBuf,
    socket: Option<PathBuf>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Some(socket) = self.socket.as_deref() {
            let _ = std::fs::remove_file(socket);
        }
    }
}

fn read_report<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read report file {}: {error}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|error| format!("failed to parse report file {}: {error}", path.display()))
}

fn run_two_process(common: &CommonOpts) -> Result<BenchReport, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("failed to resolve current executable: {error}"))?;
    let pid = std::process::id();
    let nanos = unique_suffix();
    let temp_dir = std::env::temp_dir().join(format!("qipc_bench_{pid}_{nanos}"));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|error| format!("failed to create temp dir {}: {error}", temp_dir.display()))?;
    let mut cleanup = Cleanup {
        dir: temp_dir.clone(),
        socket: None,
    };

    let (endpoint, auto_endpoint) = match common.endpoint.as_deref() {
        Some(endpoint) => (endpoint.to_owned(), false),
        None => match common.transport {
            TransportChoice::Shm => (format!("quant_ipc_bench_{pid}_{nanos}"), true),
            TransportChoice::Uds => (format!("/tmp/qipc_b_{pid}_{nanos}.sock"), true),
            TransportChoice::Ring => {
                return Err("ring does not support two-process mode".to_owned());
            }
        },
    };
    if auto_endpoint && common.transport == TransportChoice::Uds {
        cleanup.socket = Some(PathBuf::from(&endpoint));
    }

    let ready_path = temp_dir.join("ready");
    let done_path = temp_dir.join("done");
    let producer_report_path = temp_dir.join("producer.json");
    let consumer_report_path = temp_dir.join("consumer.json");

    // --- consumer child -----------------------------------------------------
    let consumer_args = role_args(
        common,
        &endpoint,
        &consumer_report_path,
        Some(&ready_path),
        Some(&done_path),
    );
    let mut consumer = ChildHandle::spawn(&exe, "consumer", &consumer_args)?;

    let timeout = Duration::from_secs(common.timeout_secs);
    let ready_deadline = Instant::now() + timeout;
    loop {
        if ready_path.exists() {
            break;
        }
        match consumer.child.try_wait() {
            Ok(Some(status)) => {
                let capture = consumer.take_output(status);
                return Err(format!(
                    "consumer exited before creating the ready file (status {}); stdout: {}; stderr: {}",
                    capture.status,
                    capture.stdout.trim(),
                    capture.stderr.trim()
                ));
            }
            Ok(None) => {}
            Err(error) => return Err(format!("failed to poll consumer child: {error}")),
        }
        if Instant::now() >= ready_deadline {
            return Err(format!(
                "consumer did not create ready file {} within {}s",
                ready_path.display(),
                timeout.as_secs()
            ));
        }
        std::thread::sleep(CHILD_POLL);
    }

    // --- producer child -----------------------------------------------------
    let producer_args = role_args(
        common,
        &endpoint,
        &producer_report_path,
        None,
        Some(&done_path),
    );
    let started = Instant::now();
    let producer = ChildHandle::spawn(&exe, "producer", &producer_args)?;
    let producer_capture = producer.wait(timeout)?;
    if !producer_capture.status.success() {
        return Err(format!(
            "producer exited with {}; stdout: {}; stderr: {}",
            producer_capture.status,
            producer_capture.stdout.trim(),
            producer_capture.stderr.trim()
        ));
    }
    let producer_report: ProducerReport = read_report(&producer_report_path)?;
    if producer_report.publish_errors != 0 {
        return Err(format!(
            "producer reported {} publish errors (first_error: {:?}); stderr: {}",
            producer_report.publish_errors,
            producer_report.first_error,
            producer_capture.stderr.trim()
        ));
    }

    // --- wait for consumer child -------------------------------------------
    let consumer_capture = consumer.wait(timeout)?;
    let elapsed_ms = elapsed_ms_since(started);
    if !consumer_capture.status.success() {
        return Err(format!(
            "consumer exited with {}; stdout: {}; stderr: {}",
            consumer_capture.status,
            consumer_capture.stdout.trim(),
            consumer_capture.stderr.trim()
        ));
    }
    let consumer_report: ConsumerReport = read_report(&consumer_report_path)?;

    Ok(BenchReport {
        transport: common.transport.as_str().to_owned(),
        mode: "two_process".to_owned(),
        events_requested: common.events,
        capacity: common.capacity,
        max_frame_bytes: common.max_frame_bytes,
        payload: common.payload.as_str().to_owned(),
        snapshot_levels: common.snapshot_levels,
        delivered: producer_report.delivered,
        dropped: producer_report.dropped,
        publish_errors: producer_report.publish_errors,
        received: consumer_report.received,
        missing_events: consumer_report.missing_events,
        transport_gaps: consumer_report.transport_gaps,
        decode_errors: consumer_report.decode_errors,
        transport_errors: consumer_report.transport_errors,
        bytes_published: producer_report.bytes_published,
        bytes_received: consumer_report.bytes_received,
        elapsed_ms,
        throughput_events_per_sec: throughput_events_per_sec(consumer_report.received, elapsed_ms),
        latency_ns: consumer_report.latency_ns,
        producer_rss_kb: producer_report.rss_kb_after,
        consumer_rss_kb: consumer_report.rss_kb_after,
        // Two-process delta: consumer process RSS after minus before.
        rss_kb_delta: rss_delta(consumer_report.rss_kb_after, consumer_report.rss_kb_before),
        endpoint,
        producer_rss_before_kb: producer_report.rss_kb_before,
        consumer_rss_before_kb: consumer_report.rss_kb_before,
    })
}

fn run_command(common: &CommonOpts) -> Result<(), String> {
    let report = match common.transport {
        TransportChoice::Ring => run_ring_in_process(common)?,
        TransportChoice::Shm | TransportChoice::Uds => run_two_process(common)?,
    };
    emit(&report, common.report_file.as_deref())
}
