//! Transport traits and shared types.

use std::fmt;
use std::time::Duration;

use quant_events::EventEnvelope;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::metrics::{MetricsHandle, TransportMetrics};

/// Which backend implements a transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    /// In-process bounded SPSC ring buffer.
    Ring,
    /// Cross-process shared memory backed by `iceoryx2`.
    SharedMemory,
    /// Cross-process Unix domain socket fallback.
    Uds,
}

impl TransportKind {
    /// Stable lower-case identifier used in reports and metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ring => "ring",
            Self::SharedMemory => "shm",
            Self::Uds => "uds",
        }
    }
}

impl fmt::Display for TransportKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A decoded event delivered to the consumer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceivedEvent {
    /// Transport-level sequence number (starts at 1 per producer).
    pub transport_seq: u64,
    /// Producer wall-clock send time (Unix epoch nanoseconds).
    pub sent_unix_ns: u64,
    /// Consumer wall-clock receive time (Unix epoch nanoseconds).
    pub receive_unix_ns: u64,
    /// Number of transport sequence numbers skipped immediately before this
    /// event (`0` for the first received event or a contiguous stream).
    pub missing_before: u64,
    /// Validated market event envelope.
    pub envelope: EventEnvelope,
}

impl ReceivedEvent {
    /// End-to-end transport latency in nanoseconds (saturating).
    #[must_use]
    pub const fn latency_ns(&self) -> u64 {
        self.receive_unix_ns.saturating_sub(self.sent_unix_ns)
    }
}

/// Why a producer rejected an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// The bounded queue / subscriber buffer was full.
    QueueFull,
}

/// Result of a single non-blocking publish attempt.
///
/// A dropped event is reported explicitly (`Ok(Dropped)`) and counted in
/// [`TransportMetrics::dropped`]; its transport sequence number is skipped so
/// the consumer can observe the loss as `missing_before > 0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The event was accepted by the transport.
    Delivered,
    /// The event was rejected and counted as dropped.
    Dropped(DropReason),
}

impl PublishOutcome {
    /// Whether the event was accepted.
    #[must_use]
    pub const fn is_delivered(self) -> bool {
        matches!(self, Self::Delivered)
    }

    /// Whether the event was dropped.
    #[must_use]
    pub const fn is_dropped(self) -> bool {
        matches!(self, Self::Dropped(_))
    }
}

/// Producer endpoint.
pub trait TransportPublisher: Send {
    /// Validate, encode and enqueue an event without blocking indefinitely.
    fn publish(&mut self, envelope: EventEnvelope) -> Result<PublishOutcome>;
    /// Wait until all events accepted so far have been flushed to the peer.
    ///
    /// Ring and shared-memory publishes are synchronous, so their default
    /// implementation is a no-op. The UDS backend waits for its writer thread
    /// to drain the bounded channel and close the socket, up to `timeout`.
    fn flush(&mut self, _timeout: Duration) -> Result<()> {
        Ok(())
    }

    /// Snapshot transport counters.
    fn metrics(&self) -> TransportMetrics;
    /// Backend kind.
    fn kind(&self) -> TransportKind;
}

/// Consumer endpoint.
pub trait TransportSubscriber: Send {
    /// Non-blocking receive (`Ok(None)` when no event is buffered).
    fn try_recv(&mut self) -> Result<Option<ReceivedEvent>>;
    /// Wait up to `timeout` for an event; `Ok(None)` on timeout.
    ///
    /// Returns [`crate::IpcError::Closed`] once the producer is gone and all
    /// buffered events have been drained (where the backend can detect it).
    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<ReceivedEvent>>;
    /// Snapshot transport counters.
    fn metrics(&self) -> TransportMetrics;
    /// Backend kind.
    fn kind(&self) -> TransportKind;
}

/// Factory / endpoint pair for an IPC channel.
///
/// Implementations: [`crate::RingTransport`], [`crate::ShmTransport`],
/// [`crate::UdsTransport`]. For UDS, a bound transport can only create a
/// subscriber and a connected transport can only create a publisher.
pub trait Transport {
    /// Producer endpoint type.
    type Publisher: TransportPublisher;
    /// Consumer endpoint type.
    type Subscriber: TransportSubscriber;

    /// Backend kind.
    fn kind(&self) -> TransportKind;
    /// Transport name (service name, socket path, or `ring`).
    fn name(&self) -> &str;
    /// Create the producer endpoint (may only be claimed once).
    fn publisher(&mut self) -> Result<Self::Publisher>;
    /// Create the consumer endpoint (may only be claimed once).
    fn subscriber(&mut self) -> Result<Self::Subscriber>;
}

/// Tracks contiguous transport sequence numbers and records observed gaps.
#[derive(Debug, Default)]
pub(crate) struct SequenceTracker {
    last_seq: Option<u64>,
}

impl SequenceTracker {
    /// Observe the next received sequence and return how many sequences were
    /// skipped before it. The first received sequence is treated as a
    /// baseline (`missing = 0`).
    pub(crate) fn observe(&mut self, seq: u64, metrics: &MetricsHandle) -> u64 {
        let missing = match self.last_seq {
            Some(last) if seq > last + 1 => seq - last - 1,
            Some(last) if seq <= last => {
                // Duplicate or out-of-order frame: record an error but do not
                // fabricate a gap count.
                metrics.record_error();
                0
            }
            _ => 0,
        };
        if missing > 0 {
            metrics.record_transport_gap(missing);
        }
        self.last_seq = Some(seq);
        missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_tracker_reports_gaps_after_baseline() {
        let metrics = MetricsHandle::new(8);
        let mut tracker = SequenceTracker::default();
        assert_eq!(tracker.observe(5, &metrics), 0);
        assert_eq!(tracker.observe(6, &metrics), 0);
        assert_eq!(tracker.observe(10, &metrics), 3);
        assert_eq!(tracker.observe(4, &metrics), 0);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.transport_gaps, 1);
        assert_eq!(snapshot.missing_events, 3);
        assert_eq!(snapshot.errors, 1);
    }

    #[test]
    fn outcome_helpers() {
        assert!(PublishOutcome::Delivered.is_delivered());
        assert!(!PublishOutcome::Delivered.is_dropped());
        assert!(PublishOutcome::Dropped(DropReason::QueueFull).is_dropped());
        assert_eq!(TransportKind::SharedMemory.as_str(), "shm");
        assert_eq!(TransportKind::Uds.to_string(), "uds");
    }
}
