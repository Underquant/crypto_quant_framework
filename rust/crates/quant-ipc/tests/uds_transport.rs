//! Integration tests for the Unix domain socket fallback transport.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use quant_core::{InstrumentId, MarketType, VenueId};
use quant_events::{
    ConnectionState, ConnectionStateEvent, EventEnvelope, EventTimestamps, MarketEvent,
    OrderBookLevel, OrderBookSnapshot, Price, Quantity, TickSide, TradeTick,
};
use quant_ipc::{
    envelope_from_event, DropReason, IpcError, PublishOutcome, ReceivedEvent, Transport,
    TransportConfig, TransportKind, TransportPublisher, TransportSubscriber, UdsTransport,
};

const RECV_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

static NEXT_SOCKET_ID: AtomicU64 = AtomicU64::new(0);

/// Unique, short socket path (`/tmp/qipc_<pid>_<n>.sock`) that is removed on
/// drop, even when a test fails early.
struct SocketPath {
    path: PathBuf,
}

impl SocketPath {
    fn new() -> Self {
        let id = NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/qipc_{}_{id}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self { path }
    }

    fn as_path(&self) -> &Path {
        &self.path
    }

    fn as_str(&self) -> &str {
        self.path.to_str().expect("utf-8 socket path")
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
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

fn stamps() -> EventTimestamps {
    EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("timestamps")
}

fn connection_envelope(sequence: u64, state: ConnectionState) -> EventEnvelope {
    let timestamp = stamps();
    EventEnvelope::new(
        sequence,
        timestamp,
        MarketEvent::ConnectionState(ConnectionStateEvent {
            symbol: None,
            timestamp,
            state,
            reason: None,
        }),
    )
    .expect("connection envelope")
}

fn trade_envelope(sequence: u64, side: TickSide, trade_id: &str) -> EventEnvelope {
    let event = MarketEvent::TradeTick(TradeTick {
        symbol: symbol(),
        timestamp: stamps(),
        price: Price::from_str_exact("42000.00").expect("price"),
        quantity: Quantity::from_str_exact("0.5").expect("quantity"),
        side,
        trade_id: trade_id.to_owned(),
    });
    envelope_from_event(sequence, event).expect("trade envelope")
}

/// Build an order book snapshot with `levels` bids and asks per side. With
/// 200 levels the encoded frame is several KiB, which is large enough to fill
/// the kernel socket buffers quickly.
fn snapshot_envelope(sequence: u64, levels: usize) -> EventEnvelope {
    let timestamp = stamps();
    let bids = (0..levels)
        .map(|index| {
            let offset = i64::try_from(index).expect("level index");
            let price = Price::from_str_exact(&format!("{}.00", 60_000 - offset)).expect("price");
            let quantity =
                Quantity::from_str_exact(&format!("{}.25", (index % 9) + 1)).expect("quantity");
            OrderBookLevel::new(price, quantity)
        })
        .collect();
    let asks = (0..levels)
        .map(|index| {
            let offset = i64::try_from(index).expect("level index");
            let price = Price::from_str_exact(&format!("{}.00", 60_001 + offset)).expect("price");
            let quantity =
                Quantity::from_str_exact(&format!("{}.50", (index % 7) + 1)).expect("quantity");
            OrderBookLevel::new(price, quantity)
        })
        .collect();
    let snapshot =
        OrderBookSnapshot::new(symbol(), timestamp, bids, asks, Some(sequence)).expect("snapshot");
    EventEnvelope::new(
        sequence,
        timestamp,
        MarketEvent::OrderBookSnapshot(snapshot),
    )
    .expect("snapshot envelope")
}

#[test]
fn uds_roundtrip_preserves_fifo_order_sequence_and_metrics() {
    let socket = SocketPath::new();
    let config = TransportConfig::new(64, 64 * 1024).expect("config");

    let mut bound = UdsTransport::bind(socket.as_path(), config.clone()).expect("bind");
    assert_eq!(bound.kind(), TransportKind::Uds);
    assert_eq!(bound.name(), socket.as_str());
    assert_eq!(bound.path(), socket.as_path());
    assert_eq!(bound.config(), &config);
    assert_eq!(bound.metrics().capacity, 64);

    // Subscriber is created before the publisher connects; the reader thread
    // is blocked in accept() and nothing is buffered yet.
    let mut subscriber = bound.subscriber().expect("subscriber");
    assert_eq!(subscriber.kind(), TransportKind::Uds);
    assert_eq!(subscriber.try_recv().expect("try_recv"), None);
    assert_eq!(
        subscriber
            .recv_timeout(Duration::ZERO)
            .expect("zero timeout"),
        None
    );

    let mut connected = UdsTransport::connect(socket.as_path(), config.clone()).expect("connect");
    assert_eq!(connected.kind(), TransportKind::Uds);
    assert_eq!(connected.name(), socket.as_str());
    assert_eq!(connected.path(), socket.as_path());
    assert_eq!(connected.config(), &config);

    let mut publisher = connected.publisher().expect("publisher");
    assert_eq!(publisher.kind(), TransportKind::Uds);

    let envelopes: Vec<EventEnvelope> = (0..10)
        .map(|index| {
            let sequence = u64::try_from(index + 1).expect("sequence");
            match index % 4 {
                0 => connection_envelope(sequence, ConnectionState::Connected),
                1 => trade_envelope(sequence, TickSide::Buy, &format!("trade-{sequence}")),
                2 => trade_envelope(sequence, TickSide::Sell, &format!("trade-{sequence}")),
                _ => snapshot_envelope(sequence, 4),
            }
        })
        .collect();

    for envelope in &envelopes {
        assert_eq!(
            publisher.publish(envelope.clone()).expect("publish"),
            PublishOutcome::Delivered
        );
    }

    for (index, expected) in envelopes.iter().enumerate() {
        let event = subscriber
            .recv_timeout(RECV_TIMEOUT)
            .expect("recv")
            .expect("event");
        assert_eq!(
            event.transport_seq,
            u64::try_from(index + 1).expect("sequence")
        );
        assert_eq!(event.missing_before, 0);
        assert_eq!(&event.envelope, expected);
        assert!(
            event.latency_ns() < 5_000_000_000,
            "latency {} ns is unreasonably high",
            event.latency_ns()
        );
        assert!(event.receive_unix_ns >= event.sent_unix_ns);
    }
    assert_eq!(subscriber.try_recv().expect("try_recv"), None);
    assert_eq!(
        subscriber
            .recv_timeout(Duration::from_millis(5))
            .expect("recv"),
        None
    );

    let publisher_metrics = publisher.metrics();
    assert_eq!(publisher_metrics.capacity, 64);
    assert_eq!(publisher_metrics.published, 10);
    assert_eq!(publisher_metrics.dropped, 0);
    assert_eq!(publisher_metrics.transport_gaps, 0);
    assert_eq!(publisher_metrics.missing_events, 0);
    assert_eq!(publisher_metrics.errors, 0);
    assert!(publisher_metrics.bytes_published > 0);
    assert!(!publisher_metrics.closed);

    // Publisher-side and subscriber-side counters are independent blocks (one
    // per endpoint, matching the cross-process deployment); the bound
    // transport and its subscriber share the subscriber-side block.
    let subscriber_metrics = subscriber.metrics();
    assert_eq!(subscriber_metrics.capacity, 64);
    assert_eq!(subscriber_metrics.published, 0);
    assert_eq!(subscriber_metrics.received, 10);
    assert_eq!(subscriber_metrics.decode_errors, 0);
    assert_eq!(subscriber_metrics.transport_gaps, 0);
    assert_eq!(subscriber_metrics.missing_events, 0);
    assert_eq!(subscriber_metrics.errors, 0);
    assert!(subscriber_metrics.bytes_received > 0);
    assert!(!subscriber_metrics.closed);

    let shared = bound.metrics();
    assert_eq!(shared.received, 10);
    assert_eq!(shared.bytes_received, subscriber_metrics.bytes_received);
    assert_eq!(shared.published, 0);

    let connected_shared = connected.metrics();
    assert_eq!(connected_shared.published, 10);
    assert_eq!(
        connected_shared.bytes_published,
        publisher_metrics.bytes_published
    );
}

#[test]
fn uds_full_queue_drops_explicitly_and_consumer_observes_gap() {
    let socket = SocketPath::new();
    // Capacity 16 still fills quickly with several-KiB snapshots (the writer
    // stalls on the kernel socket buffer once the subscriber stops draining),
    // while leaving enough room for the small trailing publishes to be
    // accepted back-to-back without racing the writer thread.
    let config = TransportConfig::new(16, 256 * 1024).expect("config");
    let mut bound = UdsTransport::bind(socket.as_path(), config.clone()).expect("bind");
    let mut subscriber = bound.subscriber().expect("subscriber");
    let mut connected = UdsTransport::connect(socket.as_path(), config).expect("connect");
    let mut publisher = connected.publisher().expect("publisher");

    // Large snapshots (~200 levels per side, several KiB per frame) fill the
    // publisher channel plus kernel socket buffers after a handful of sends.
    let large = snapshot_envelope(1, 200);
    let mut dropped = 0u64;
    let mut delivered_before_drop = 0u64;
    let publish_deadline = Instant::now() + Duration::from_secs(10);
    for _ in 0..5000 {
        assert!(
            Instant::now() < publish_deadline,
            "publish loop did not trigger a drop before the deadline"
        );
        match publisher.publish(large.clone()).expect("publish") {
            PublishOutcome::Delivered => {
                if dropped == 0 {
                    delivered_before_drop += 1;
                }
            }
            PublishOutcome::Dropped(reason) => {
                assert_eq!(reason, DropReason::QueueFull);
                dropped += 1;
                break;
            }
        }
    }
    assert!(dropped >= 1, "expected at least one transport-level drop");
    assert!(delivered_before_drop >= 1);

    // Drain everything that was accepted before the drop.
    let mut received: Vec<ReceivedEvent> = Vec::new();
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < drain_deadline,
            "drain loop exceeded the deadline"
        );
        match subscriber
            .recv_timeout(Duration::from_millis(500))
            .expect("recv")
        {
            Some(event) => received.push(event),
            None => break,
        }
    }
    assert_eq!(
        received.len(),
        usize::try_from(delivered_before_drop).expect("delivered count")
    );
    for (index, event) in received.iter().enumerate() {
        assert_eq!(
            event.transport_seq,
            u64::try_from(index + 1).expect("sequence")
        );
        assert_eq!(event.missing_before, 0);
    }

    // Publish small events after draining: the first one carries the skipped
    // sequence number of the dropped event(s) in `missing_before`.
    let trailing: Vec<EventEnvelope> = (0..5)
        .map(|index| {
            let sequence = u64::try_from(index + 1).expect("sequence");
            trade_envelope(sequence, TickSide::Buy, &format!("after-{sequence}"))
        })
        .collect();
    let trailing_count = u64::try_from(trailing.len()).expect("trailing count");
    for envelope in &trailing {
        assert_eq!(
            publisher.publish(envelope.clone()).expect("publish"),
            PublishOutcome::Delivered
        );
    }

    let first_tail_seq = delivered_before_drop + 1 + dropped;
    let mut tail: Vec<ReceivedEvent> = Vec::new();
    for _ in 0..trailing.len() {
        let event = subscriber
            .recv_timeout(RECV_TIMEOUT)
            .expect("recv")
            .expect("trailing event");
        tail.push(event);
    }
    assert_eq!(tail[0].transport_seq, first_tail_seq);
    assert_eq!(tail[0].missing_before, dropped);
    assert!(tail[0].missing_before > 0);
    for (index, event) in tail.iter().enumerate() {
        assert_eq!(
            event.transport_seq,
            first_tail_seq + u64::try_from(index).expect("index")
        );
        assert_eq!(event.envelope, trailing[index]);
        if index > 0 {
            assert_eq!(event.missing_before, 0);
        }
    }
    assert!(received
        .iter()
        .chain(tail.iter())
        .any(|e| e.missing_before > 0));

    let publisher_metrics = publisher.metrics();
    assert_eq!(
        publisher_metrics.published,
        delivered_before_drop + trailing_count
    );
    assert_eq!(publisher_metrics.dropped, dropped);
    assert_eq!(publisher_metrics.errors, 0);
    assert!(publisher_metrics.bytes_published > 0);
    assert!(!publisher_metrics.closed);

    let subscriber_metrics = subscriber.metrics();
    assert_eq!(
        subscriber_metrics.received,
        delivered_before_drop + trailing_count
    );
    assert!(subscriber_metrics.transport_gaps >= 1);
    assert!(subscriber_metrics.missing_events >= 1);
    assert_eq!(subscriber_metrics.missing_events, dropped);
    assert_eq!(subscriber_metrics.decode_errors, 0);
    assert_eq!(subscriber_metrics.errors, 0);
    assert!(subscriber_metrics.bytes_received > 0);
}

#[test]
fn uds_validation_and_claim_errors() {
    let socket = SocketPath::new();
    let config = TransportConfig::new(16, 512).expect("config");
    let mut bound = UdsTransport::bind(socket.as_path(), config.clone()).expect("bind");

    assert!(matches!(bound.publisher(), Err(IpcError::Config(_))));
    let mut subscriber = bound.subscriber().expect("first subscriber");
    assert!(matches!(
        bound.subscriber(),
        Err(IpcError::AlreadyClaimed(_))
    ));

    let mut connected = UdsTransport::connect(socket.as_path(), config).expect("connect");
    assert!(matches!(connected.subscriber(), Err(IpcError::Config(_))));
    let mut publisher = connected.publisher().expect("first publisher");
    assert!(matches!(
        connected.publisher(),
        Err(IpcError::AlreadyClaimed(_))
    ));

    // Invalid envelope: rejected before any sequence number is consumed.
    let mut invalid = connection_envelope(1, ConnectionState::Connected);
    invalid.schema_version = 999;
    assert!(matches!(
        publisher.publish(invalid),
        Err(IpcError::InvalidEvent(_))
    ));

    // Oversized payload: rejected with FrameTooLarge before any sequence
    // number is consumed.
    let oversized = snapshot_envelope(1, 64);
    assert!(matches!(
        publisher.publish(oversized),
        Err(IpcError::FrameTooLarge { .. })
    ));

    // Both failures above must leave the transport sequence at 1.
    let first = connection_envelope(1, ConnectionState::Connected);
    assert_eq!(
        publisher.publish(first.clone()).expect("publish"),
        PublishOutcome::Delivered
    );
    let rx_first = subscriber
        .recv_timeout(RECV_TIMEOUT)
        .expect("recv")
        .expect("first event");
    assert_eq!(rx_first.transport_seq, 1);
    assert_eq!(rx_first.missing_before, 0);
    assert_eq!(rx_first.envelope, first);

    let second = trade_envelope(2, TickSide::Sell, "t-2");
    assert_eq!(
        publisher.publish(second.clone()).expect("publish"),
        PublishOutcome::Delivered
    );
    let rx_second = subscriber
        .recv_timeout(RECV_TIMEOUT)
        .expect("recv")
        .expect("second event");
    assert_eq!(rx_second.transport_seq, 2);
    assert_eq!(rx_second.missing_before, 0);
    assert_eq!(rx_second.envelope, second);

    let publisher_metrics = publisher.metrics();
    assert_eq!(publisher_metrics.published, 2);
    assert_eq!(publisher_metrics.dropped, 0);
    assert_eq!(publisher_metrics.errors, 0);
    let subscriber_metrics = subscriber.metrics();
    assert_eq!(subscriber_metrics.received, 2);
    assert_eq!(subscriber_metrics.decode_errors, 0);
    assert_eq!(subscriber_metrics.errors, 0);
    assert_eq!(subscriber_metrics.transport_gaps, 0);
}

#[test]
fn uds_duplicate_bind_is_rejected_and_path_reusable_after_drop() {
    let socket = SocketPath::new();
    let config = TransportConfig::new(16, 64 * 1024).expect("config");

    let first = UdsTransport::bind(socket.as_path(), config.clone()).expect("first bind");
    assert!(
        socket.as_path().exists(),
        "bound socket file must exist on disk"
    );
    assert!(matches!(
        UdsTransport::bind(socket.as_path(), config.clone()),
        Err(IpcError::Config(_))
    ));

    drop(first);
    assert!(
        !socket.as_path().exists(),
        "dropping a bound transport must unlink the socket file"
    );

    let mut rebound = UdsTransport::bind(socket.as_path(), config.clone()).expect("rebind");
    let mut subscriber = rebound.subscriber().expect("subscriber");
    let mut connected = UdsTransport::connect(socket.as_path(), config).expect("connect");
    let mut publisher = connected.publisher().expect("publisher");

    let envelope = connection_envelope(1, ConnectionState::Reconnecting);
    assert_eq!(
        publisher.publish(envelope.clone()).expect("publish"),
        PublishOutcome::Delivered
    );
    let event = subscriber
        .recv_timeout(RECV_TIMEOUT)
        .expect("recv")
        .expect("event");
    assert_eq!(event.transport_seq, 1);
    assert_eq!(event.missing_before, 0);
    assert_eq!(event.envelope, envelope);
}

#[test]
fn uds_connect_times_out_for_missing_socket_and_rejects_empty_path() {
    let socket = SocketPath::new();
    let config = TransportConfig::default().with_connect_timeout(Duration::from_millis(50));
    let started = Instant::now();
    let error = UdsTransport::connect(socket.as_path(), config).expect_err("connect must fail");
    let elapsed = started.elapsed();
    assert!(
        matches!(error, IpcError::Io(_)),
        "unexpected error variant: {error}"
    );
    assert!(
        elapsed >= Duration::from_millis(40),
        "connect gave up too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "connect timed out too slowly: {elapsed:?}"
    );

    let config = TransportConfig::new(8, 4096).expect("config");
    assert!(matches!(
        UdsTransport::bind("", config.clone()),
        Err(IpcError::Config(_))
    ));
    assert!(matches!(
        UdsTransport::connect("", config),
        Err(IpcError::Config(_))
    ));
}

#[test]
fn uds_publisher_drop_drains_buffered_events_then_reports_closed() {
    let socket = SocketPath::new();
    let config = TransportConfig::new(64, 64 * 1024).expect("config");
    let mut bound = UdsTransport::bind(socket.as_path(), config.clone()).expect("bind");
    let mut subscriber = bound.subscriber().expect("subscriber");
    let mut connected = UdsTransport::connect(socket.as_path(), config).expect("connect");
    let mut publisher = connected.publisher().expect("publisher");

    let total = 20u64;
    for sequence in 1..=total {
        let envelope = trade_envelope(sequence, TickSide::Buy, &format!("trade-{sequence}"));
        assert_eq!(
            publisher.publish(envelope).expect("publish"),
            PublishOutcome::Delivered
        );
    }
    drop(publisher);

    // EOF is observed asynchronously by the reader thread, so poll for
    // `Closed` instead of expecting it immediately.
    let mut received: Vec<ReceivedEvent> = Vec::new();
    let mut closed = false;
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    while Instant::now() < deadline {
        match subscriber.recv_timeout(Duration::from_millis(50)) {
            Ok(Some(event)) => received.push(event),
            Ok(None) => {}
            Err(IpcError::Closed) => {
                closed = true;
                break;
            }
            Err(other) => panic!("unexpected recv error: {other}"),
        }
    }
    assert!(
        closed,
        "subscriber did not observe Closed within {CLOSE_TIMEOUT:?}"
    );
    assert_eq!(received.len(), usize::try_from(total).expect("total"));
    for (index, event) in received.iter().enumerate() {
        assert_eq!(
            event.transport_seq,
            u64::try_from(index + 1).expect("sequence")
        );
        assert_eq!(event.missing_before, 0);
    }

    let metrics = subscriber.metrics();
    assert!(metrics.closed);
    assert_eq!(metrics.received, total);
    assert_eq!(metrics.transport_gaps, 0);
    assert_eq!(metrics.errors, 0);
    assert!(matches!(subscriber.try_recv(), Err(IpcError::Closed)));
    assert!(matches!(
        subscriber.recv_timeout(Duration::from_millis(10)),
        Err(IpcError::Closed)
    ));
}
