//! In-process bounded SPSC ring transport.
//!
//! Events are moved (not serialized) through a preallocated `rtrb` ring. A
//! full ring drops the new event, increments `dropped`, and skips its
//! transport sequence number so the consumer observes `missing_before > 0`.
//! Zero-copy means `bytes_published` / `bytes_received` stay 0 for this
//! backend.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use quant_events::EventEnvelope;
use rtrb::{Consumer, Producer, PushError, RingBuffer};

use crate::config::TransportConfig;
use crate::error::{IpcError, Result};
use crate::frame::unix_ns_now;
use crate::metrics::{MetricsHandle, TransportMetrics};
use crate::transport::{
    DropReason, PublishOutcome, ReceivedEvent, SequenceTracker, Transport, TransportKind,
    TransportPublisher, TransportSubscriber,
};

/// Frame stored inside the in-process ring.
#[derive(Debug)]
struct RingFrame {
    transport_seq: u64,
    sent_unix_ns: u64,
    envelope: EventEnvelope,
}

/// Factory for an in-process SPSC ring.
#[derive(Debug)]
pub struct RingTransport {
    name: String,
    capacity: usize,
    metrics: MetricsHandle,
    producer: Mutex<Option<Producer<RingFrame>>>,
    consumer: Mutex<Option<Consumer<RingFrame>>>,
}

impl RingTransport {
    /// Create a ring transport with the configured capacity.
    pub fn new(config: TransportConfig) -> Result<Self> {
        config.validate()?;
        let (producer, consumer) = RingBuffer::new(config.capacity);
        Ok(Self {
            name: "ring".to_owned(),
            capacity: config.capacity,
            metrics: MetricsHandle::new(config.capacity),
            producer: Mutex::new(Some(producer)),
            consumer: Mutex::new(Some(consumer)),
        })
    }

    /// Configured capacity.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Shared metrics handle (both endpoints observe the same counters).
    #[must_use]
    pub fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }
}

impl Transport for RingTransport {
    type Publisher = RingPublisher;
    type Subscriber = RingSubscriber;

    fn kind(&self) -> TransportKind {
        TransportKind::Ring
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn publisher(&mut self) -> Result<Self::Publisher> {
        let producer = self
            .producer
            .lock()
            .map_err(|_| IpcError::Config("ring producer lock poisoned".into()))?
            .take()
            .ok_or_else(|| IpcError::AlreadyClaimed("ring publisher".into()))?;
        Ok(RingPublisher {
            producer,
            capacity: self.capacity,
            next_seq: 1,
            metrics: self.metrics.clone(),
        })
    }

    fn subscriber(&mut self) -> Result<Self::Subscriber> {
        let consumer = self
            .consumer
            .lock()
            .map_err(|_| IpcError::Config("ring consumer lock poisoned".into()))?
            .take()
            .ok_or_else(|| IpcError::AlreadyClaimed("ring subscriber".into()))?;
        Ok(RingSubscriber {
            consumer,
            capacity: self.capacity,
            tracker: SequenceTracker::default(),
            metrics: self.metrics.clone(),
        })
    }
}

/// In-process producer endpoint.
#[derive(Debug)]
pub struct RingPublisher {
    producer: Producer<RingFrame>,
    capacity: usize,
    next_seq: u64,
    metrics: MetricsHandle,
}

impl TransportPublisher for RingPublisher {
    fn publish(&mut self, envelope: EventEnvelope) -> Result<PublishOutcome> {
        envelope.validate()?;
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let frame = RingFrame {
            transport_seq: seq,
            sent_unix_ns: unix_ns_now(),
            envelope,
        };
        match self.producer.push(frame) {
            Ok(()) => {
                self.metrics.record_published(0);
                let depth = self.capacity.saturating_sub(self.producer.slots());
                self.metrics.observe_depth(depth);
                Ok(PublishOutcome::Delivered)
            }
            Err(PushError::Full(_dropped)) => {
                self.metrics.record_dropped();
                Ok(PublishOutcome::Dropped(DropReason::QueueFull))
            }
        }
    }

    fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Ring
    }
}

/// In-process consumer endpoint.
#[derive(Debug)]
pub struct RingSubscriber {
    consumer: Consumer<RingFrame>,
    capacity: usize,
    tracker: SequenceTracker,
    metrics: MetricsHandle,
}

impl RingSubscriber {
    fn pop_event(&mut self) -> Result<Option<ReceivedEvent>> {
        match self.consumer.pop() {
            Ok(frame) => {
                let missing_before = self.tracker.observe(frame.transport_seq, &self.metrics);
                let receive_unix_ns = unix_ns_now();
                self.metrics.record_received(0);
                let depth = self.capacity.saturating_sub(self.consumer.slots());
                self.metrics.observe_depth(depth);
                Ok(Some(ReceivedEvent {
                    transport_seq: frame.transport_seq,
                    sent_unix_ns: frame.sent_unix_ns,
                    receive_unix_ns,
                    missing_before,
                    envelope: frame.envelope,
                }))
            }
            Err(rtrb::PopError::Empty) => {
                if self.consumer.is_abandoned() {
                    self.metrics.mark_closed();
                    Err(IpcError::Closed)
                } else {
                    Ok(None)
                }
            }
        }
    }
}

impl TransportSubscriber for RingSubscriber {
    fn try_recv(&mut self) -> Result<Option<ReceivedEvent>> {
        self.pop_event()
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<ReceivedEvent>> {
        if timeout.is_zero() {
            return self.pop_event();
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self.pop_event()? {
                return Ok(Some(event));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(Duration::from_micros(50)));
        }
    }

    fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Ring
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{connection_event, envelope, trade_event};
    use quant_events::{ConnectionState, MarketEvent};

    #[test]
    fn fifo_order_sequence_and_metrics() {
        let mut transport = RingTransport::new(TransportConfig::new(8, 4096).unwrap()).unwrap();
        let mut publisher = transport.publisher().unwrap();
        let mut subscriber = transport.subscriber().unwrap();

        let first = envelope(
            1,
            MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
        );
        let second = envelope(2, trade_event());
        assert_eq!(
            publisher.publish(first.clone()).unwrap(),
            PublishOutcome::Delivered
        );
        assert_eq!(
            publisher.publish(second.clone()).unwrap(),
            PublishOutcome::Delivered
        );

        let first_rx = subscriber.try_recv().unwrap().expect("first");
        let second_rx = subscriber.try_recv().unwrap().expect("second");
        assert_eq!(first_rx.transport_seq, 1);
        assert_eq!(first_rx.envelope, first);
        assert_eq!(first_rx.missing_before, 0);
        assert_eq!(second_rx.transport_seq, 2);
        assert_eq!(second_rx.envelope, second);
        assert_eq!(second_rx.missing_before, 0);
        assert!(subscriber.try_recv().unwrap().is_none());

        let metrics = subscriber.metrics();
        assert_eq!(metrics.capacity, 8);
        assert_eq!(metrics.published, 2);
        assert_eq!(metrics.received, 2);
        assert_eq!(metrics.dropped, 0);
        assert_eq!(metrics.transport_gaps, 0);
    }

    #[test]
    fn full_ring_drops_newest_and_consumer_observes_gap() {
        let mut transport = RingTransport::new(TransportConfig::new(2, 4096).unwrap()).unwrap();
        let mut publisher = transport.publisher().unwrap();
        let mut subscriber = transport.subscriber().unwrap();

        for seq in 1..=4 {
            let event = envelope(
                seq,
                MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
            );
            let outcome = publisher.publish(event).unwrap();
            if seq <= 2 {
                assert_eq!(outcome, PublishOutcome::Delivered);
            } else {
                assert_eq!(
                    outcome,
                    PublishOutcome::Dropped(DropReason::QueueFull),
                    "ring must reject the newest event when full"
                );
            }
        }
        assert_eq!(publisher.metrics().dropped, 2);

        let first = subscriber.try_recv().unwrap().expect("seq 1");
        assert_eq!(first.transport_seq, 1);
        assert_eq!(first.missing_before, 0);
        let second = subscriber.try_recv().unwrap().expect("seq 2");
        assert_eq!(second.transport_seq, 2);
        assert_eq!(second.missing_before, 0);
        assert!(subscriber.try_recv().unwrap().is_none());

        // Publish after draining so the consumer can observe the skipped ids.
        let fifth = envelope(
            5,
            MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
        );
        assert_eq!(publisher.publish(fifth).unwrap(), PublishOutcome::Delivered);
        let event = subscriber.try_recv().unwrap().expect("seq 5");
        assert_eq!(event.transport_seq, 5);
        assert_eq!(event.missing_before, 2);
        let metrics = subscriber.metrics();
        assert_eq!(metrics.transport_gaps, 1);
        assert_eq!(metrics.missing_events, 2);
    }

    #[test]
    fn closing_producer_surfaces_closed_after_drain() {
        let mut transport = RingTransport::new(TransportConfig::new(4, 4096).unwrap()).unwrap();
        let mut publisher = transport.publisher().unwrap();
        let mut subscriber = transport.subscriber().unwrap();
        publisher
            .publish(envelope(
                1,
                MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
            ))
            .unwrap();
        drop(publisher);

        assert!(subscriber.try_recv().unwrap().is_some());
        assert!(matches!(subscriber.try_recv(), Err(IpcError::Closed)));
        assert!(matches!(
            subscriber.recv_timeout(Duration::from_millis(1)),
            Err(IpcError::Closed)
        ));
        assert!(subscriber.metrics().closed);
    }

    #[test]
    fn recv_timeout_returns_none_then_delivers() {
        let mut transport = RingTransport::new(TransportConfig::new(4, 4096).unwrap()).unwrap();
        let mut publisher = transport.publisher().unwrap();
        let mut subscriber = transport.subscriber().unwrap();

        assert_eq!(subscriber.try_recv().unwrap(), None);
        assert!(subscriber
            .recv_timeout(Duration::from_millis(2))
            .unwrap()
            .is_none());

        publisher
            .publish(envelope(
                1,
                MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
            ))
            .unwrap();
        let event = subscriber
            .recv_timeout(Duration::from_millis(50))
            .unwrap()
            .expect("event");
        assert_eq!(event.transport_seq, 1);
        assert!(event.latency_ns() < 5_000_000_000);
    }

    #[test]
    fn endpoints_can_only_be_claimed_once() {
        let mut transport = RingTransport::new(TransportConfig::new(2, 4096).unwrap()).unwrap();
        let _publisher = transport.publisher().unwrap();
        let _subscriber = transport.subscriber().unwrap();
        assert!(matches!(
            transport.publisher(),
            Err(IpcError::AlreadyClaimed(_))
        ));
        assert!(matches!(
            transport.subscriber(),
            Err(IpcError::AlreadyClaimed(_))
        ));
        assert_eq!(transport.kind(), TransportKind::Ring);
        assert_eq!(transport.name(), "ring");
        assert_eq!(transport.capacity(), 2);
        assert_eq!(transport.metrics().capacity, 2);
    }

    #[test]
    fn invalid_envelope_is_rejected_without_consuming_sequence() {
        let mut transport = RingTransport::new(TransportConfig::new(2, 4096).unwrap()).unwrap();
        let mut publisher = transport.publisher().unwrap();
        let mut subscriber = transport.subscriber().unwrap();

        let mut invalid = envelope(
            1,
            MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
        );
        invalid.schema_version = 999;
        assert!(matches!(
            publisher.publish(invalid),
            Err(IpcError::InvalidEvent(_))
        ));
        publisher
            .publish(envelope(
                1,
                MarketEvent::ConnectionState(connection_event(ConnectionState::Connected)),
            ))
            .unwrap();
        let event = subscriber.try_recv().unwrap().expect("event");
        assert_eq!(event.transport_seq, 1);
        assert_eq!(event.missing_before, 0);
        let _ = trade_event();
    }
}
