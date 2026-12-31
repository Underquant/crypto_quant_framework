//! Bounded, loss-aware event queue between producers (venue streams) and
//! downstream consumers (strategies, persistence, IPC).
//!
//! Dropping a market-data event is a correctness event, not just a performance
//! metric: the publisher increments a drop counter and reports queue pressure so
//! the caller can trigger resynchronisation. `publish().await` applies
//! backpressure instead of dropping.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use quant_events::MarketEvent;
use tokio::sync::mpsc;

use crate::error::{GatewayError, Result};

/// Shared counters for one bounded queue.
#[derive(Clone, Debug)]
pub struct QueueMetrics {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    capacity: usize,
    published: AtomicU64,
    dropped: AtomicU64,
    high_water: AtomicUsize,
}

impl QueueMetrics {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                capacity,
                published: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                high_water: AtomicUsize::new(0),
            }),
        }
    }

    /// Configured queue capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Events accepted into the queue so far.
    #[must_use]
    pub fn published(&self) -> u64 {
        self.inner.published.load(Ordering::Relaxed)
    }

    /// Events rejected because the queue was full or closed.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// Maximum queue depth observed.
    #[must_use]
    pub fn high_water(&self) -> usize {
        self.inner.high_water.load(Ordering::Relaxed)
    }
}

/// Reason a queued event was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishError {
    /// Queue is at capacity.
    Full,
    /// Consumer side has been dropped.
    Closed,
}

/// Cloneable producer handle.
#[derive(Clone, Debug)]
pub struct EventPublisher {
    tx: mpsc::Sender<MarketEvent>,
    metrics: QueueMetrics,
}

impl EventPublisher {
    /// Non-blocking publish; increments drop metrics when the queue is full.
    pub fn try_publish(&self, event: MarketEvent) -> std::result::Result<(), PublishError> {
        match self.tx.try_send(event) {
            Ok(()) => {
                self.record_published();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics.inner.dropped.fetch_add(1, Ordering::Relaxed);
                Err(PublishError::Full)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.metrics.inner.dropped.fetch_add(1, Ordering::Relaxed);
                Err(PublishError::Closed)
            }
        }
    }

    /// Publish with backpressure; fails only when the consumer is gone.
    pub async fn publish(&self, event: MarketEvent) -> Result<()> {
        self.tx.send(event).await.map_err(|_| {
            self.metrics.inner.dropped.fetch_add(1, Ordering::Relaxed);
            GatewayError::QueueClosed
        })?;
        self.record_published();
        Ok(())
    }

    /// Current queue depth (events waiting to be consumed).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.tx.max_capacity().saturating_sub(self.tx.capacity())
    }

    /// Shared metrics handle.
    #[must_use]
    pub fn metrics(&self) -> &QueueMetrics {
        &self.metrics
    }

    fn record_published(&self) {
        self.metrics.inner.published.fetch_add(1, Ordering::Relaxed);
        let depth = self.depth();
        self.metrics
            .inner
            .high_water
            .fetch_max(depth, Ordering::Relaxed);
    }
}

/// Consumer handle.
#[derive(Debug)]
pub struct EventSubscriber {
    rx: mpsc::Receiver<MarketEvent>,
    metrics: QueueMetrics,
}

impl EventSubscriber {
    /// Await the next event; `None` once all publishers are dropped.
    pub async fn recv(&mut self) -> Option<MarketEvent> {
        self.rx.recv().await
    }

    /// Try to receive an event without waiting.
    pub fn try_recv(&mut self) -> std::result::Result<MarketEvent, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Shared metrics handle.
    #[must_use]
    pub fn metrics(&self) -> &QueueMetrics {
        &self.metrics
    }
}

/// Create a bounded queue pair. Capacity must be greater than zero.
pub fn bounded_event_queue(capacity: usize) -> Result<(EventPublisher, EventSubscriber)> {
    if capacity == 0 {
        return Err(GatewayError::Config(
            "event queue capacity must be greater than zero".into(),
        ));
    }
    let (tx, rx) = mpsc::channel(capacity);
    let metrics = QueueMetrics::new(capacity);
    Ok((
        EventPublisher {
            tx,
            metrics: metrics.clone(),
        },
        EventSubscriber { rx, metrics },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_events::{ConnectionState, ConnectionStateEvent, EventTimestamps};

    fn event() -> MarketEvent {
        MarketEvent::ConnectionState(ConnectionStateEvent {
            symbol: None,
            timestamp: EventTimestamps::capture_without_exchange_ts().expect("timestamps"),
            state: ConnectionState::Connected,
            reason: None,
        })
    }

    #[tokio::test]
    async fn full_queue_reports_drop_and_preserves_fifo() {
        let (publisher, mut subscriber) = bounded_event_queue(2).expect("queue");
        assert!(publisher.try_publish(event()).is_ok());
        assert!(publisher.try_publish(event()).is_ok());
        assert_eq!(publisher.try_publish(event()), Err(PublishError::Full));

        assert_eq!(publisher.metrics().published(), 2);
        assert_eq!(publisher.metrics().dropped(), 1);
        assert_eq!(publisher.metrics().high_water(), 2);

        assert!(subscriber.recv().await.is_some());
        assert!(subscriber.recv().await.is_some());
        assert!(subscriber.try_recv().is_err());
    }

    #[tokio::test]
    async fn zero_capacity_is_rejected() {
        assert!(matches!(
            bounded_event_queue(0),
            Err(GatewayError::Config(_))
        ));
    }

    #[tokio::test]
    async fn closed_subscriber_is_reported() {
        let (publisher, subscriber) = bounded_event_queue(1).expect("queue");
        drop(subscriber);
        assert_eq!(publisher.try_publish(event()), Err(PublishError::Closed));
        assert!(matches!(
            publisher.publish(event()).await,
            Err(GatewayError::QueueClosed)
        ));
    }

    #[tokio::test]
    async fn async_publish_applies_backpressure() {
        let (publisher, mut subscriber) = bounded_event_queue(1).expect("queue");
        publisher.publish(event()).await.expect("first fits");

        let pusher = publisher.clone();
        let handle = tokio::spawn(async move { pusher.publish(event()).await });
        tokio::task::yield_now().await;
        assert!(!handle.is_finished());
        assert!(subscriber.recv().await.is_some());
        handle.await.expect("join").expect("published after drain");
        assert_eq!(publisher.metrics().dropped(), 0);
    }
}
