//! Lock-free counters shared by transport endpoints.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Point-in-time snapshot of transport counters.
///
/// - `published`: events accepted by the producer endpoint (sequence allocated).
/// - `dropped`: events rejected by the producer because the buffer was full
///   (sequence skipped; never silent).
/// - `received`: events successfully decoded and returned to the consumer.
/// - `decode_errors`: frames that failed validation/decoding (framing skipped).
/// - `transport_gaps`: number of times the consumer observed a non-contiguous
///   transport sequence number.
/// - `missing_events`: total number of skipped transport sequence numbers
///   observed by the consumer (`sum(seq - last_seq - 1)`).
/// - `errors`: low-level transport failures (socket write/reset/protocol).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportMetrics {
    /// Configured queue capacity.
    pub capacity: usize,
    /// Events accepted by the producer so far.
    pub published: u64,
    /// Events dropped by the producer due to a full buffer.
    pub dropped: u64,
    /// Events received by the consumer.
    pub received: u64,
    /// Frames that failed decoding or event validation.
    pub decode_errors: u64,
    /// Number of sequence discontinuities observed by the consumer.
    pub transport_gaps: u64,
    /// Total missing sequence numbers observed by the consumer.
    pub missing_events: u64,
    /// Encoded payload bytes accepted by the producer.
    pub bytes_published: u64,
    /// Encoded payload bytes received by the consumer.
    pub bytes_received: u64,
    /// Maximum buffered depth observed (best effort).
    pub high_water: usize,
    /// Low-level transport / protocol errors.
    pub errors: u64,
    /// Whether the transport is closed / peer gone (best effort).
    pub closed: bool,
}

/// Shared counter block used by both in-process endpoints.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    capacity: AtomicUsize,
    published: AtomicU64,
    dropped: AtomicU64,
    received: AtomicU64,
    decode_errors: AtomicU64,
    transport_gaps: AtomicU64,
    missing_events: AtomicU64,
    bytes_published: AtomicU64,
    bytes_received: AtomicU64,
    high_water: AtomicUsize,
    errors: AtomicU64,
    closed: AtomicUsize,
}

/// Cheaply cloneable handle to a [`Counters`] block.
#[derive(Clone, Debug, Default)]
pub struct MetricsHandle {
    inner: Arc<Counters>,
}

impl MetricsHandle {
    /// Create a fresh metrics block for a queue of `capacity` frames.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let inner = Counters::default();
        inner.capacity.store(capacity, Ordering::Relaxed);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Record an event accepted by the producer.
    pub fn record_published(&self, bytes: usize) {
        self.inner.published.fetch_add(1, Ordering::Relaxed);
        self.inner
            .bytes_published
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Record an event dropped by the producer and update high-water mark.
    pub fn record_dropped(&self) {
        self.inner.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a successfully decoded event returned to the consumer.
    pub fn record_received(&self, bytes: usize) {
        self.inner.received.fetch_add(1, Ordering::Relaxed);
        self.inner
            .bytes_received
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Record a decode/validation failure.
    pub fn record_decode_error(&self) {
        self.inner.decode_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a low-level transport or protocol error.
    pub fn record_error(&self) {
        self.inner.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an observed transport sequence gap of `missing` events.
    pub fn record_transport_gap(&self, missing: u64) {
        self.inner.transport_gaps.fetch_add(1, Ordering::Relaxed);
        self.inner
            .missing_events
            .fetch_add(missing, Ordering::Relaxed);
    }

    /// Update the high-water mark to at least `depth`.
    pub fn observe_depth(&self, depth: usize) {
        self.inner.high_water.fetch_max(depth, Ordering::Relaxed);
    }

    /// Mark the transport closed.
    pub fn mark_closed(&self) {
        self.inner.closed.store(1, Ordering::Relaxed);
    }

    /// Whether the transport has been marked closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Relaxed) != 0
    }

    /// Snapshot all counters.
    #[must_use]
    pub fn snapshot(&self) -> TransportMetrics {
        TransportMetrics {
            capacity: self.inner.capacity.load(Ordering::Relaxed),
            published: self.inner.published.load(Ordering::Relaxed),
            dropped: self.inner.dropped.load(Ordering::Relaxed),
            received: self.inner.received.load(Ordering::Relaxed),
            decode_errors: self.inner.decode_errors.load(Ordering::Relaxed),
            transport_gaps: self.inner.transport_gaps.load(Ordering::Relaxed),
            missing_events: self.inner.missing_events.load(Ordering::Relaxed),
            bytes_published: self.inner.bytes_published.load(Ordering::Relaxed),
            bytes_received: self.inner.bytes_received.load(Ordering::Relaxed),
            high_water: self.inner.high_water.load(Ordering::Relaxed),
            errors: self.inner.errors.load(Ordering::Relaxed),
            closed: self.inner.closed.load(Ordering::Relaxed) != 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_accumulate_and_snapshot() {
        let metrics = MetricsHandle::new(16);
        metrics.record_published(10);
        metrics.record_published(20);
        metrics.record_dropped();
        metrics.record_received(15);
        metrics.record_decode_error();
        metrics.record_error();
        metrics.record_transport_gap(3);
        metrics.observe_depth(5);
        metrics.mark_closed();

        let snap = metrics.snapshot();
        assert_eq!(snap.capacity, 16);
        assert_eq!(snap.published, 2);
        assert_eq!(snap.dropped, 1);
        assert_eq!(snap.received, 1);
        assert_eq!(snap.decode_errors, 1);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.transport_gaps, 1);
        assert_eq!(snap.missing_events, 3);
        assert_eq!(snap.bytes_published, 30);
        assert_eq!(snap.bytes_received, 15);
        assert_eq!(snap.high_water, 5);
        assert!(snap.closed);
    }

    #[test]
    fn clones_share_one_counter_block() {
        let first = MetricsHandle::new(4);
        let second = first.clone();
        first.record_published(1);
        assert_eq!(second.snapshot().published, 1);
    }
}
