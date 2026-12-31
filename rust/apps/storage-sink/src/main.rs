//! `storage-sink` — consume `quant-ipc` events and persist them through `quant-storage`.
//!
//! Scope is local IPC + local Parquet files only: no network listeners, no
//! credentials, no trading paths. Logs go to stderr; the machine-readable
//! summary is printed to stdout as a single JSON line.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use quant_ipc::{
    IpcError, ShmSubscriber, ShmTransport, Transport, TransportConfig, TransportMetrics,
    TransportSubscriber, UdsSubscriber, UdsTransport, DEFAULT_MAX_FRAME_BYTES,
};
use quant_storage::{AppendOutcome, Compression, ParquetStore, StorageConfig};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum TransportArg {
    Shm,
    Uds,
}

impl TransportArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Shm => "shm",
            Self::Uds => "uds",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "storage-sink",
    about = "Consume quant-ipc market events and write raw + standardized Parquet (quant-storage). No network, no credentials."
)]
struct Cli {
    /// IPC transport backend (cross-process only; ring is in-process).
    #[arg(long, value_enum)]
    transport: TransportArg,

    /// SHM service name or UDS socket path (must match the producer).
    #[arg(long)]
    endpoint: String,

    /// Root directory for raw/ and standardized/ Parquet layers.
    #[arg(long)]
    root: PathBuf,

    /// IPC queue capacity in events (must match the producer for shm).
    #[arg(long, default_value_t = 1024)]
    capacity: usize,

    /// Maximum encoded payload size per frame (must match the producer for shm).
    #[arg(long, default_value_t = DEFAULT_MAX_FRAME_BYTES)]
    max_frame_bytes: usize,

    /// Stop after receiving this many events (required for SHM unless --done-file is used).
    #[arg(long)]
    events: Option<u64>,

    /// Stop once this file exists and the queue is empty (SHM stop signal).
    #[arg(long)]
    done_file: Option<PathBuf>,

    /// Write this file once the subscriber is ready (start the producer after it appears).
    #[arg(long)]
    ready_file: Option<PathBuf>,

    /// Hard deadline for the receive loop.
    #[arg(long, default_value_t = 60)]
    timeout_secs: u64,

    /// Disable event_id deduplication (default: dedup enabled).
    #[arg(long)]
    no_dedup: bool,

    /// Parquet compression codec.
    #[arg(long, value_enum, default_value_t = CompressionArg::Snappy)]
    compression: CompressionArg,

    /// Also write the JSON report to this file.
    #[arg(long)]
    report_file: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CompressionArg {
    Snappy,
    Zstd,
    Uncompressed,
}

impl CompressionArg {
    const fn to_compression(self) -> Compression {
        match self {
            Self::Snappy => Compression::Snappy,
            Self::Zstd => Compression::Zstd,
            Self::Uncompressed => Compression::Uncompressed,
        }
    }
}

/// Machine-readable summary printed to stdout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct SinkSummary {
    transport: &'static str,
    endpoint: String,
    received: u64,
    missing_events: u64,
    transport_gaps: u64,
    events_stored: u64,
    duplicates_skipped: u64,
    raw_rows_written: u64,
    rows_written: u64,
    files_written: u64,
    tables: BTreeMap<String, u64>,
    transport_errors: u64,
    storage_errors: u64,
    first_error: Option<String>,
    stop_reason: &'static str,
    elapsed_ms: u64,
    transport_metrics: TransportMetrics,
}

enum SubscriberHandle {
    Shm {
        _transport: ShmTransport,
        subscriber: ShmSubscriber,
    },
    Uds {
        _transport: UdsTransport,
        subscriber: UdsSubscriber,
    },
}

impl SubscriberHandle {
    fn subscriber_mut(&mut self) -> &mut dyn TransportSubscriber {
        match self {
            Self::Shm { subscriber, .. } => subscriber,
            Self::Uds { subscriber, .. } => subscriber,
        }
    }

    fn metrics(&self) -> TransportMetrics {
        match self {
            Self::Shm { subscriber, .. } => subscriber.metrics(),
            Self::Uds { subscriber, .. } => subscriber.metrics(),
        }
    }
}

struct RunOutcome {
    summary: SinkSummary,
    failed: bool,
}

fn main() -> ExitCode {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_owned());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    match run() {
        Ok(outcome) => {
            match serde_json::to_string(&outcome.summary) {
                Ok(line) => println!("{line}"),
                Err(error) => {
                    eprintln!("storage-sink: failed to serialize summary: {error}");
                    return ExitCode::FAILURE;
                }
            }
            if outcome.failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("storage-sink error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<RunOutcome, String> {
    let cli = Cli::parse();
    if cli.endpoint.trim().is_empty() {
        return Err("--endpoint must not be empty".into());
    }
    if cli.capacity == 0 {
        return Err("--capacity must be greater than zero".into());
    }
    if cli.transport == TransportArg::Shm && cli.events.is_none() && cli.done_file.is_none() {
        return Err("shm has no peer-close signal: pass --events N or --done-file PATH".into());
    }
    let transport_config =
        TransportConfig::new(cli.capacity, cli.max_frame_bytes).map_err(|e| e.to_string())?;
    let storage_config = StorageConfig::new(&cli.root)
        .with_compression(cli.compression.to_compression())
        .with_dedup(!cli.no_dedup);
    let mut store = ParquetStore::open(storage_config).map_err(|e| e.to_string())?;
    let mut handle = match cli.transport {
        TransportArg::Shm => {
            let mut transport = ShmTransport::new(&cli.endpoint, transport_config)
                .map_err(|e| format!("shm transport: {e}"))?;
            let subscriber = transport
                .subscriber()
                .map_err(|e| format!("shm subscriber: {e}"))?;
            SubscriberHandle::Shm {
                _transport: transport,
                subscriber,
            }
        }
        TransportArg::Uds => {
            let mut transport = UdsTransport::bind(&cli.endpoint, transport_config)
                .map_err(|e| format!("uds bind: {e}"))?;
            let subscriber = transport
                .subscriber()
                .map_err(|e| format!("uds subscriber: {e}"))?;
            SubscriberHandle::Uds {
                _transport: transport,
                subscriber,
            }
        }
    };
    if let Some(ready) = &cli.ready_file {
        std::fs::write(ready, b"ready\n")
            .map_err(|e| format!("write ready file {}: {e}", ready.display()))?;
    }
    tracing::info!(
        transport = cli.transport.as_str(),
        endpoint = %cli.endpoint,
        root = %cli.root.display(),
        capacity = cli.capacity,
        max_frame_bytes = cli.max_frame_bytes,
        "storage-sink listening"
    );

    let started = Instant::now();
    let deadline = Duration::from_secs(cli.timeout_secs.max(1));
    let mut received: u64 = 0;
    let mut missing_events: u64 = 0;
    let mut transport_gaps: u64 = 0;
    let mut transport_errors: u64 = 0;
    let mut storage_errors: u64 = 0;
    let mut first_error: Option<String> = None;
    let mut stop_reason: &'static str = "closed";
    let mut idle_polls: u32 = 0;

    loop {
        if started.elapsed() >= deadline {
            stop_reason = "timeout";
            storage_errors += 1;
            if first_error.is_none() {
                first_error = Some(format!(
                    "timed out after {} s with {received} events received",
                    cli.timeout_secs
                ));
            }
            break;
        }
        if let Some(target) = cli.events {
            if received >= target {
                stop_reason = "event_limit";
                break;
            }
        }
        let result = handle
            .subscriber_mut()
            .recv_timeout(Duration::from_millis(25));
        match result {
            Ok(Some(event)) => {
                idle_polls = 0;
                received += 1;
                if event.missing_before > 0 {
                    transport_gaps += 1;
                    missing_events += event.missing_before;
                    tracing::warn!(
                        transport_seq = event.transport_seq,
                        missing_before = event.missing_before,
                        "ipc transport gap observed"
                    );
                }
                match store.append_envelope(&event.envelope) {
                    Ok(AppendOutcome::Stored { .. }) | Ok(AppendOutcome::Duplicate { .. }) => {}
                    Err(error) => {
                        storage_errors += 1;
                        tracing::error!(%error, transport_seq = event.transport_seq, "storage append failed");
                        if first_error.is_none() {
                            first_error = Some(error.to_string());
                        }
                        break;
                    }
                }
            }
            Ok(None) => {
                idle_polls = idle_polls.saturating_add(1);
                if cli.transport == TransportArg::Shm {
                    if let Some(done) = &cli.done_file {
                        if idle_polls >= 4 && done.exists() {
                            let extra = handle
                                .subscriber_mut()
                                .try_recv()
                                .map_err(|e| format!("ipc try_recv: {e}"))?;
                            if extra.is_none() {
                                stop_reason = "done_file";
                                break;
                            }
                        }
                    }
                }
            }
            Err(IpcError::Closed) => {
                stop_reason = "closed";
                break;
            }
            Err(error) => {
                transport_errors += 1;
                tracing::error!(%error, "ipc receive failed");
                if first_error.is_none() {
                    first_error = Some(format!("ipc receive: {error}"));
                }
                stop_reason = "transport_error";
                break;
            }
        }
    }

    let transport_metrics = handle.metrics();
    let report = store.flush().map_err(|e| e.to_string())?;
    tracing::info!(
        received,
        events_stored = report.events_stored,
        duplicates_skipped = report.duplicates_skipped,
        files_written = report.files_written,
        rows_written = report.total_rows_written(),
        "storage-sink finished"
    );
    let summary = SinkSummary {
        transport: cli.transport.as_str(),
        endpoint: cli.endpoint,
        received,
        missing_events,
        transport_gaps,
        events_stored: u64::try_from(report.events_stored).unwrap_or(u64::MAX),
        duplicates_skipped: u64::try_from(report.duplicates_skipped).unwrap_or(u64::MAX),
        raw_rows_written: report.raw_rows_written,
        rows_written: report.rows_written,
        files_written: u64::try_from(report.files_written).unwrap_or(u64::MAX),
        tables: report.tables,
        transport_errors: transport_errors.max(transport_metrics.errors),
        storage_errors,
        first_error: first_error.clone(),
        stop_reason,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        transport_metrics,
    };
    if let Some(report_path) = &cli.report_file {
        let json = serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?;
        std::fs::write(report_path, json)
            .map_err(|e| format!("write report {}: {e}", report_path.display()))?;
    }
    let failed = storage_errors > 0 || transport_errors > 0 || summary.transport_errors > 0;
    Ok(RunOutcome { summary, failed })
}
