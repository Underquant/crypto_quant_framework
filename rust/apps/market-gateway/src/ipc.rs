//! Optional `quant-ipc` output for `market-gateway`.
//!
//! When `--ipc-transport` is given, every parsed [`MarketEvent`] that reaches
//! the local queue consumer is also wrapped into an `EventEnvelope` and
//! published to a `quant-ipc` transport (`ring`, `shm` or `uds`). Local queue
//! accounting is unchanged; the IPC path keeps its own counters so drops and
//! failures are always visible in the JSON summary and on stderr.
//!
//! Only local IPC mechanisms are used here (in-process ring, shared memory,
//! Unix domain sockets). No network I/O, credentials or account endpoints are
//! involved.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use quant_events::{EventEnvelope, MarketEvent};
use quant_ipc::{
    envelope_from_event, IpcError, PublishOutcome, RingSubscriber, RingTransport, ShmTransport,
    Transport, TransportConfig, TransportKind, TransportMetrics, TransportPublisher,
    TransportSubscriber, UdsTransport,
};
use serde::Serialize;

use crate::AppError;

/// Poll interval used while waiting for `--ipc-ready-file`.
const READY_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Receive timeout used by the in-process ring drainer thread.
const RING_DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// IPC transport selector for the CLI (`--ipc-transport`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum IpcTransportArg {
    /// In-process bounded SPSC ring (drained by an internal task).
    Ring,
    /// Cross-process shared memory (`iceoryx2`) service.
    Shm,
    /// Cross-process Unix domain socket.
    Uds,
}

impl IpcTransportArg {
    /// Stable lower-case identifier used in JSON summaries and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ring => "ring",
            Self::Shm => "shm",
            Self::Uds => "uds",
        }
    }

    /// Matching `quant-ipc` transport kind.
    #[must_use]
    pub const fn kind(self) -> TransportKind {
        match self {
            Self::Ring => TransportKind::Ring,
            Self::Shm => TransportKind::SharedMemory,
            Self::Uds => TransportKind::Uds,
        }
    }

    /// Whether this transport needs an explicit endpoint (service name / socket path).
    #[must_use]
    pub const fn requires_endpoint(self) -> bool {
        matches!(self, Self::Shm | Self::Uds)
    }
}

/// Resolved IPC output settings (one per `run_*_with_ipc` call).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpcSettings {
    /// Transport backend.
    pub transport: IpcTransportArg,
    /// Shared-memory service name (`shm`) or socket path (`uds`); ignored for ring.
    pub endpoint: Option<String>,
    /// Transport queue capacity (must be greater than zero).
    pub capacity: usize,
    /// Maximum encoded envelope payload in bytes.
    pub max_frame_bytes: usize,
    /// If set, wait for this path to exist before opening the transport (handled by `run_cli`).
    pub ready_file: Option<PathBuf>,
    /// Maximum time to wait for `ready_file`.
    pub ready_timeout: Duration,
    /// Maximum time to wait for buffered IPC frames to flush on shutdown.
    pub flush_timeout: Duration,
}

impl IpcSettings {
    /// Settings for the self-contained in-process ring transport.
    #[must_use]
    pub fn ring(capacity: usize, max_frame_bytes: usize) -> Self {
        Self {
            transport: IpcTransportArg::Ring,
            endpoint: None,
            capacity,
            max_frame_bytes,
            ready_file: None,
            ready_timeout: Duration::from_secs(10),
            flush_timeout: Duration::from_secs(5),
        }
    }

    /// Validate the transport configuration and endpoint requirements.
    pub fn validate(&self) -> Result<(), AppError> {
        // Rejects zero capacity and too small / too large frame budgets.
        let _config = TransportConfig::new(self.capacity, self.max_frame_bytes)?;
        if self.transport.requires_endpoint() {
            let _endpoint = self.required_endpoint()?;
        }
        Ok(())
    }

    /// Endpoint for transports that require one; rejects missing or blank values.
    fn required_endpoint(&self) -> Result<String, AppError> {
        match self.endpoint.as_deref() {
            Some(endpoint) if !endpoint.trim().is_empty() => Ok(endpoint.to_owned()),
            _ => Err(AppError::Args(format!(
                "--ipc-endpoint is required and must not be empty for --ipc-transport {}",
                self.transport.as_str()
            ))),
        }
    }
}

/// Wait until `path` exists, polling every 10 ms up to `timeout`.
///
/// Consumers that must create the shared-memory subscriber or bind the UDS
/// socket first can use `--ipc-ready-file` as a simple handshake.
pub async fn wait_for_ready_file(path: &Path, timeout: Duration) -> Result<(), AppError> {
    let started = Instant::now();
    loop {
        if path.exists() {
            tracing::debug!(ready_file = %path.display(), "ipc ready file present");
            return Ok(());
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            tracing::warn!(
                ready_file = %path.display(),
                ?timeout,
                "timed out waiting for ipc ready file"
            );
            return Err(AppError::ReadyTimeout(timeout));
        }
        tokio::time::sleep(timeout.saturating_sub(elapsed).min(READY_POLL_INTERVAL)).await;
    }
}

/// Machine-readable IPC counters included in the JSON summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IpcSummary {
    /// `ring`, `shm` or `uds`.
    pub transport: &'static str,
    /// Service name (`shm`) or socket path (`uds`); omitted for ring.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Events accepted by the transport (`PublishOutcome::Delivered`).
    pub published: u64,
    /// Events rejected by the transport because its queue was full.
    pub dropped: u64,
    /// Publish attempts that returned an error (transport closed, backend, ...).
    pub publish_errors: u64,
    /// Events that could not be converted into a valid `EventEnvelope`.
    pub conversion_errors: u64,
    /// Encoded payload bytes accepted by the transport.
    pub bytes_published: u64,
    /// Low-level transport errors reported by the backend.
    pub transport_errors: u64,
    /// Whether the transport is (or was observed as) closed.
    pub closed: bool,
    /// Error returned by the final flush, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flush_error: Option<String>,
    /// Events received by the internal ring drainer (ring only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub received: Option<u64>,
    /// Transport sequence numbers skipped (sum of `missing_before`; ring only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_events: Option<u64>,
    /// Number of received events with `missing_before > 0` (ring only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_gaps: Option<u64>,
    /// Receive/decode errors observed by the ring drainer (ring only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_errors: Option<u64>,
}

/// Counters collected by the internal in-process ring drainer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RingDrainSummary {
    /// Events popped from the ring.
    pub received: u64,
    /// Sum of `missing_before` across received events.
    pub missing_events: u64,
    /// Number of received events that skipped at least one sequence number.
    pub transport_gaps: u64,
    /// Non-`Closed` receive errors observed while draining.
    pub decode_errors: u64,
    /// Whether the drainer observed `IpcError::Closed` (producer gone).
    pub closed: bool,
}

/// Handle to the background thread draining the internal ring transport.
#[derive(Debug)]
pub struct RingDrainer {
    handle: std::thread::JoinHandle<RingDrainSummary>,
}

impl RingDrainer {
    /// Wait for the drainer to observe the closed ring and return its counters.
    #[must_use]
    pub fn join(self) -> RingDrainSummary {
        match self.handle.join() {
            Ok(summary) => summary,
            Err(_) => {
                tracing::warn!("ring ipc drainer thread panicked");
                RingDrainSummary::default()
            }
        }
    }
}

/// Drains the in-process ring subscriber until the producer is dropped.
fn drain_ring(mut subscriber: RingSubscriber) -> RingDrainSummary {
    let mut summary = RingDrainSummary::default();
    loop {
        match subscriber.recv_timeout(RING_DRAIN_POLL_INTERVAL) {
            Ok(Some(event)) => {
                summary.received += 1;
                if event.missing_before > 0 {
                    summary.transport_gaps += 1;
                    summary.missing_events += event.missing_before;
                    tracing::warn!(
                        transport_seq = event.transport_seq,
                        missing_before = event.missing_before,
                        "ring ipc sequence gap observed"
                    );
                }
            }
            Ok(None) => {}
            Err(IpcError::Closed) => {
                summary.closed = true;
                break;
            }
            Err(error) => {
                summary.decode_errors += 1;
                tracing::warn!(%error, "ring ipc receive error");
            }
        }
    }
    summary
}

/// IPC publisher wrapper that accounts for every event attempted.
pub struct IpcOutput {
    publisher: Box<dyn TransportPublisher>,
    transport: TransportKind,
    endpoint: Option<String>,
    next_sequence: u64,
    published: u64,
    dropped: u64,
    publish_errors: u64,
    conversion_errors: u64,
    closed: bool,
    flush_error: Option<String>,
    final_metrics: Option<TransportMetrics>,
}

impl fmt::Debug for IpcOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IpcOutput")
            .field("transport", &self.transport)
            .field("endpoint", &self.endpoint)
            .field("next_sequence", &self.next_sequence)
            .field("published", &self.published)
            .field("dropped", &self.dropped)
            .field("publish_errors", &self.publish_errors)
            .field("conversion_errors", &self.conversion_errors)
            .field("closed", &self.closed)
            .field("flush_error", &self.flush_error)
            .finish_non_exhaustive()
    }
}

impl IpcOutput {
    /// Wrap an already constructed publisher (useful for tests and embedding).
    #[must_use]
    pub fn from_publisher(
        publisher: Box<dyn TransportPublisher>,
        transport: TransportKind,
        endpoint: Option<String>,
    ) -> Self {
        Self {
            publisher,
            transport,
            endpoint,
            next_sequence: 1,
            published: 0,
            dropped: 0,
            publish_errors: 0,
            conversion_errors: 0,
            closed: false,
            flush_error: None,
            final_metrics: None,
        }
    }

    /// Construct the transport described by `settings`.
    ///
    /// Returns the publisher wrapper plus, for the ring backend, a handle to
    /// the internal drainer thread that must be joined after the publisher is
    /// dropped. All construction failures are returned here, before any
    /// adapter or replay work starts.
    pub fn from_settings(settings: &IpcSettings) -> Result<(Self, Option<RingDrainer>), AppError> {
        settings.validate()?;
        let config = TransportConfig::new(settings.capacity, settings.max_frame_bytes)?;
        match settings.transport {
            IpcTransportArg::Ring => {
                let mut transport = RingTransport::new(config)?;
                let publisher = transport.publisher()?;
                let subscriber = transport.subscriber()?;
                let handle = std::thread::Builder::new()
                    .name("qipc-ring-drain".to_owned())
                    .spawn(move || drain_ring(subscriber))?;
                if settings.endpoint.is_some() {
                    tracing::debug!("--ipc-endpoint is ignored for the in-process ring transport");
                }
                tracing::info!(
                    transport = "ring",
                    capacity = settings.capacity,
                    "ipc ring transport ready"
                );
                let output = Self::from_publisher(Box::new(publisher), TransportKind::Ring, None);
                Ok((output, Some(RingDrainer { handle })))
            }
            IpcTransportArg::Shm => {
                let endpoint = settings.required_endpoint()?;
                let mut transport = ShmTransport::new(&endpoint, config)?;
                let publisher = transport.publisher()?;
                tracing::info!(
                    transport = "shm",
                    endpoint = %endpoint,
                    capacity = settings.capacity,
                    max_frame_bytes = settings.max_frame_bytes,
                    "ipc shm transport ready"
                );
                let output = Self::from_publisher(
                    Box::new(publisher),
                    TransportKind::SharedMemory,
                    Some(endpoint),
                );
                Ok((output, None))
            }
            IpcTransportArg::Uds => {
                let endpoint = settings.required_endpoint()?;
                let mut transport = UdsTransport::connect(&endpoint, config)?;
                let publisher = transport.publisher()?;
                tracing::info!(
                    transport = "uds",
                    endpoint = %endpoint,
                    capacity = settings.capacity,
                    max_frame_bytes = settings.max_frame_bytes,
                    "ipc uds transport ready"
                );
                let output =
                    Self::from_publisher(Box::new(publisher), TransportKind::Uds, Some(endpoint));
                Ok((output, None))
            }
        }
    }

    /// Convert and publish one event.
    ///
    /// A transport-side drop is returned as `Ok(PublishOutcome::Dropped(_))`
    /// and counted; conversion and publish failures are counted and returned
    /// as `Err`. Callers keep draining local events in every case.
    pub fn publish_event(&mut self, event: &MarketEvent) -> Result<PublishOutcome, IpcError> {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        let envelope: EventEnvelope = match envelope_from_event(sequence, event.clone()) {
            Ok(envelope) => envelope,
            Err(error) => {
                self.conversion_errors += 1;
                tracing::warn!(sequence, %error, "failed to convert event for ipc output");
                return Err(error);
            }
        };
        match self.publisher.publish(envelope) {
            Ok(PublishOutcome::Delivered) => {
                self.published += 1;
                Ok(PublishOutcome::Delivered)
            }
            Ok(PublishOutcome::Dropped(reason)) => {
                self.dropped += 1;
                tracing::warn!(
                    sequence,
                    reason = ?reason,
                    "ipc transport dropped event because its queue is full"
                );
                Ok(PublishOutcome::Dropped(reason))
            }
            Err(error) => {
                self.publish_errors += 1;
                if matches!(error, IpcError::Closed) {
                    self.closed = true;
                }
                tracing::warn!(sequence, %error, "ipc publish failed");
                Err(error)
            }
        }
    }

    /// Flush buffered frames to the peer, recording any error in `flush_error`.
    pub fn flush(&mut self, timeout: Duration) -> Result<(), IpcError> {
        match self.publisher.flush(timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                if matches!(error, IpcError::Closed) {
                    self.closed = true;
                }
                self.flush_error = Some(error.to_string());
                tracing::warn!(%error, ?timeout, "ipc flush failed");
                Err(error)
            }
        }
    }

    /// Snapshot of the underlying transport counters (final snapshot after `finish_summary`).
    #[must_use]
    pub fn metrics(&self) -> TransportMetrics {
        if let Some(metrics) = &self.final_metrics {
            return metrics.clone();
        }
        self.publisher.metrics()
    }

    /// Next envelope sequence number that will be allocated.
    #[must_use]
    pub const fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Flush, snapshot counters and build the JSON summary for this output.
    pub fn finish_summary(&mut self, flush_timeout: Duration) -> IpcSummary {
        let _ = self.flush(flush_timeout);
        let metrics = self.publisher.metrics();
        self.final_metrics = Some(metrics.clone());
        let summary = IpcSummary {
            transport: self.transport.as_str(),
            endpoint: self.endpoint.clone(),
            published: self.published,
            dropped: self.dropped,
            publish_errors: self.publish_errors,
            conversion_errors: self.conversion_errors,
            bytes_published: metrics.bytes_published,
            transport_errors: metrics.errors,
            closed: metrics.closed || self.closed,
            flush_error: self.flush_error.clone(),
            received: None,
            missing_events: None,
            transport_gaps: None,
            decode_errors: None,
        };
        tracing::info!(
            transport = summary.transport,
            published = summary.published,
            dropped = summary.dropped,
            publish_errors = summary.publish_errors,
            conversion_errors = summary.conversion_errors,
            bytes_published = summary.bytes_published,
            transport_errors = summary.transport_errors,
            closed = summary.closed,
            "ipc output finished"
        );
        summary
    }
}
