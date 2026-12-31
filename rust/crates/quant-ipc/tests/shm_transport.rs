//! Integration tests for the `iceoryx2` shared-memory transport.
//!
//! Every test uses a unique service name (`quant_ipc_shm_<tag>_<pid>_<n>`) so
//! the tests can run in parallel without sharing services.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use quant_core::{InstrumentId, MarketType, VenueId};
use quant_events::{
    ConnectionState, ConnectionStateEvent, EventEnvelope, EventTimestamps, MarketEvent, Price,
    Quantity, TickSide, TradeTick,
};
use quant_ipc::{
    encode_envelope, encode_frame, unix_ns_now, DropReason, IpcError, PublishOutcome, ShmPublisher,
    ShmSubscriber, ShmTransport, Transport, TransportConfig, TransportKind, TransportPublisher,
    TransportSubscriber, MIN_FRAME_BYTES,
};

static NEXT_SERVICE: AtomicU64 = AtomicU64::new(0);

fn unique_name(tag: &str) -> String {
    let index = NEXT_SERVICE.fetch_add(1, Ordering::Relaxed);
    format!("quant_ipc_shm_{tag}_{}_{}", std::process::id(), index)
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

fn connection_envelope(sequence: u64, state: ConnectionState) -> EventEnvelope {
    let timestamps =
        EventTimestamps::from_exchange_ms(1_700_000_000_000 + sequence as i64).expect("stamps");
    let event = MarketEvent::ConnectionState(ConnectionStateEvent {
        symbol: None,
        timestamp: timestamps,
        state,
        reason: None,
    });
    EventEnvelope::new(sequence, timestamps, event).expect("envelope")
}

fn trade_envelope(sequence: u64, trade_id: &str, side: TickSide) -> EventEnvelope {
    let timestamps =
        EventTimestamps::from_exchange_ms(1_700_000_100_000 + sequence as i64).expect("stamps");
    let event = MarketEvent::TradeTick(TradeTick {
        symbol: symbol(),
        timestamp: timestamps,
        price: Price::from_str_exact("42000.00").expect("price"),
        quantity: Quantity::from_str_exact("0.5").expect("qty"),
        side,
        trade_id: trade_id.to_owned(),
    });
    EventEnvelope::new(sequence, timestamps, event).expect("envelope")
}

#[test]
fn same_process_roundtrip_is_fifo_with_consistent_metrics() {
    let name = unique_name("roundtrip");
    let config = TransportConfig::new(16, 4096).expect("config");
    let mut transport = ShmTransport::new(&name, config.clone()).expect("transport");
    assert_eq!(transport.kind(), TransportKind::SharedMemory);
    assert_eq!(transport.name(), name);
    assert_eq!(transport.config(), &config);

    let mut subscriber = transport.subscriber().expect("subscriber");
    let mut publisher = transport.publisher().expect("publisher");
    assert_eq!(publisher.kind(), TransportKind::SharedMemory);
    assert_eq!(subscriber.kind(), TransportKind::SharedMemory);

    // Empty queue: try_recv and a short recv_timeout both report no event.
    assert!(subscriber.try_recv().expect("empty try_recv").is_none());
    assert!(subscriber
        .recv_timeout(Duration::from_millis(5))
        .expect("short timeout")
        .is_none());

    let mut expected = Vec::new();
    for index in 0..10u64 {
        let envelope = if index % 2 == 0 {
            let state = if index % 4 == 0 {
                ConnectionState::Connected
            } else {
                ConnectionState::Disconnected
            };
            connection_envelope(index + 1, state)
        } else {
            let side = if index % 4 == 1 {
                TickSide::Buy
            } else {
                TickSide::Sell
            };
            trade_envelope(index + 1, &format!("trade-{index}"), side)
        };
        let outcome = publisher
            .publish(envelope.clone())
            .expect("publish must succeed");
        assert_eq!(outcome, PublishOutcome::Delivered, "event {index}");
        expected.push(envelope);
    }

    let first = subscriber
        .recv_timeout(Duration::from_millis(500))
        .expect("recv_timeout")
        .expect("first event");
    let mut received = vec![first];
    while let Some(event) = subscriber.try_recv().expect("try_recv") {
        received.push(event);
    }
    assert_eq!(received.len(), expected.len());

    for (index, (event, envelope)) in received.iter().zip(expected.iter()).enumerate() {
        assert_eq!(event.transport_seq, index as u64 + 1);
        assert_eq!(event.missing_before, 0);
        assert_eq!(&event.envelope, envelope);
        assert!(event.receive_unix_ns >= event.sent_unix_ns);
        assert!(
            event.latency_ns() < 10_000_000_000,
            "latency {} ns is unreasonable",
            event.latency_ns()
        );
    }
    assert!(subscriber.try_recv().expect("drained").is_none());
    assert!(subscriber
        .recv_timeout(Duration::ZERO)
        .expect("zero timeout")
        .is_none());

    let publisher_metrics = publisher.metrics();
    assert_eq!(publisher_metrics.capacity, config.capacity);
    assert_eq!(publisher_metrics.published, 10);
    assert_eq!(publisher_metrics.dropped, 0);
    assert_eq!(publisher_metrics.errors, 0);
    assert!(publisher_metrics.bytes_published > 0);

    let subscriber_metrics = subscriber.metrics();
    assert_eq!(subscriber_metrics.capacity, config.capacity);
    assert_eq!(subscriber_metrics.received, 10);
    assert_eq!(subscriber_metrics.decode_errors, 0);
    assert_eq!(subscriber_metrics.transport_gaps, 0);
    assert_eq!(subscriber_metrics.missing_events, 0);
    assert_eq!(subscriber_metrics.errors, 0);
    assert!(!subscriber_metrics.closed);
    assert!(subscriber_metrics.bytes_received > 0);
    assert_eq!(
        subscriber_metrics.bytes_received,
        publisher_metrics.bytes_published
    );
}

#[test]
fn separate_transports_exchange_events_over_the_same_service() {
    let name = unique_name("cross");
    let config = TransportConfig::new(8, 4096).expect("config");

    // Consumer node opens the service first and creates the subscriber.
    let mut consumer = ShmTransport::new(&name, config.clone()).expect("consumer transport");
    let mut subscriber = consumer.subscriber().expect("subscriber");

    // Producer node opens the same service with the same configuration.
    let mut producer = ShmTransport::new(&name, config.clone()).expect("producer transport");
    assert_eq!(producer.name(), name);
    let mut publisher = producer.publisher().expect("publisher");

    let mut expected = Vec::new();
    for sequence in 1..=3u64 {
        let envelope = trade_envelope(sequence, &format!("cross-{sequence}"), TickSide::Buy);
        assert_eq!(
            publisher.publish(envelope.clone()).expect("publish"),
            PublishOutcome::Delivered
        );
        expected.push(envelope);
    }

    for (index, envelope) in expected.iter().enumerate() {
        let event = subscriber
            .recv_timeout(Duration::from_millis(500))
            .expect("recv_timeout")
            .expect("event");
        assert_eq!(event.transport_seq, index as u64 + 1);
        assert_eq!(event.missing_before, 0);
        assert_eq!(&event.envelope, envelope);
    }
    assert!(subscriber.try_recv().expect("drained").is_none());
    assert_eq!(publisher.metrics().published, 3);
    assert_eq!(subscriber.metrics().received, 3);
    assert_eq!(subscriber.metrics().capacity, config.capacity);
}

#[test]
fn full_buffer_drops_are_counted_and_consumer_observes_gap() {
    let name = unique_name("full");
    let config = TransportConfig::new(2, 4096).expect("config");
    let mut transport = ShmTransport::new(&name, config.clone()).expect("transport");
    let mut subscriber = transport.subscriber().expect("subscriber");
    let mut publisher = transport.publisher().expect("publisher");

    const BURST: u64 = 64;
    let mut delivered = 0u64;
    let mut dropped = 0u64;
    let mut sent = Vec::new();
    for sequence in 1..=BURST {
        let envelope = connection_envelope(sequence, ConnectionState::Connected);
        match publisher.publish(envelope.clone()).expect("publish") {
            PublishOutcome::Delivered => delivered += 1,
            PublishOutcome::Dropped(reason) => {
                assert_eq!(reason, DropReason::QueueFull);
                dropped += 1;
            }
        }
        sent.push(envelope);
    }
    assert!(delivered >= 1, "first events must fit the empty buffer");
    assert!(dropped >= 1, "burst larger than capacity must drop events");
    assert_eq!(delivered + dropped, BURST);

    let publish_metrics = publisher.metrics();
    assert_eq!(publish_metrics.published, delivered);
    assert_eq!(publish_metrics.dropped, dropped);
    assert_eq!(publish_metrics.errors, 0);

    let mut received = Vec::new();
    while let Some(event) = subscriber.try_recv().expect("try_recv") {
        received.push(event);
        assert!(
            received.len() as u64 <= BURST,
            "subscriber must not invent events"
        );
    }
    assert_eq!(received.len() as u64, delivered);
    for (index, event) in received.iter().enumerate() {
        assert_eq!(event.transport_seq, index as u64 + 1);
        assert_eq!(event.missing_before, 0);
        assert_eq!(event.envelope, sent[index]);
    }
    assert!(subscriber.try_recv().expect("drained").is_none());

    // Publish after draining so the skipped sequence numbers surface as a gap.
    let final_sequence = BURST + 1;
    let final_envelope = connection_envelope(final_sequence, ConnectionState::Connected);
    assert_eq!(
        publisher
            .publish(final_envelope.clone())
            .expect("final publish"),
        PublishOutcome::Delivered
    );
    let final_event = subscriber
        .recv_timeout(Duration::from_millis(500))
        .expect("recv_timeout")
        .expect("final event");
    assert_eq!(final_event.transport_seq, final_sequence);
    assert_eq!(final_event.missing_before, dropped);
    assert!(final_event.missing_before > 0);
    assert_eq!(final_event.envelope, final_envelope);

    let subscriber_metrics = subscriber.metrics();
    assert_eq!(subscriber_metrics.received, delivered + 1);
    assert_eq!(subscriber_metrics.transport_gaps, 1);
    assert_eq!(subscriber_metrics.missing_events, dropped);
    assert_eq!(subscriber_metrics.decode_errors, 0);
    assert_eq!(subscriber_metrics.errors, 0);

    let publish_metrics = publisher.metrics();
    assert_eq!(publish_metrics.published, delivered + 1);
    assert_eq!(publish_metrics.dropped, dropped);
}

#[test]
fn invalid_envelopes_and_oversized_frames_consume_no_sequence() {
    let name = unique_name("validation");
    let default_config = TransportConfig::default();

    // Empty / reserved / invalid service names and invalid configs fail cleanly.
    assert!(matches!(
        ShmTransport::new("", default_config.clone()),
        Err(IpcError::Config(_))
    ));
    assert!(matches!(
        ShmTransport::new("iox2://reserved", default_config.clone()),
        Err(IpcError::Config(_))
    ));
    let zero_capacity = TransportConfig {
        capacity: 0,
        ..default_config.clone()
    };
    assert!(matches!(
        ShmTransport::new(&name, zero_capacity),
        Err(IpcError::Config(_))
    ));
    let tiny_frames = TransportConfig {
        max_frame_bytes: MIN_FRAME_BYTES - 1,
        ..default_config
    };
    assert!(matches!(
        ShmTransport::new(&name, tiny_frames),
        Err(IpcError::Config(_))
    ));

    // Size the frame budget so the small event fits and the large trade does not.
    let small_event = connection_envelope(1, ConnectionState::Connected);
    let small_len = encode_envelope(&small_event, 4096)
        .expect("encode small event")
        .len();
    let max_frame_bytes = small_len.max(MIN_FRAME_BYTES);
    let large_trade = trade_envelope(2, &"x".repeat(1024), TickSide::Buy);
    let large_len = encode_envelope(&large_trade, 4096)
        .expect("encode large trade")
        .len();
    assert!(
        large_len > max_frame_bytes,
        "test payload {large_len} must exceed max_frame_bytes {max_frame_bytes}"
    );

    let config = TransportConfig::new(8, max_frame_bytes).expect("config");
    let mut transport = ShmTransport::new(&name, config.clone()).expect("transport");
    let mut subscriber = transport.subscriber().expect("subscriber");
    let mut publisher = transport.publisher().expect("publisher");

    // Endpoints can only be claimed once each.
    assert!(matches!(
        transport.publisher(),
        Err(IpcError::AlreadyClaimed(_))
    ));
    assert!(matches!(
        transport.subscriber(),
        Err(IpcError::AlreadyClaimed(_))
    ));

    // Invalid envelope: rejected before encoding, no sequence or metrics spent.
    let mut invalid = connection_envelope(1, ConnectionState::Connected);
    invalid.schema_version = 999;
    assert!(matches!(
        publisher.publish(invalid),
        Err(IpcError::InvalidEvent(_))
    ));
    assert_eq!(publisher.metrics().published, 0);
    assert_eq!(publisher.metrics().dropped, 0);
    assert_eq!(publisher.metrics().errors, 0);

    // Oversized frame: rejected by encode_frame, no sequence or metrics spent.
    assert!(matches!(
        publisher.publish(large_trade),
        Err(IpcError::FrameTooLarge { .. })
    ));
    assert_eq!(publisher.metrics().published, 0);
    assert_eq!(publisher.metrics().dropped, 0);
    assert_eq!(publisher.metrics().errors, 0);
    assert!(subscriber.try_recv().expect("empty").is_none());

    // The next valid event still uses transport sequence 1.
    let valid = connection_envelope(7, ConnectionState::Connected);
    assert_eq!(
        publisher.publish(valid.clone()).expect("publish valid"),
        PublishOutcome::Delivered
    );
    let event = subscriber
        .recv_timeout(Duration::from_millis(500))
        .expect("recv_timeout")
        .expect("event");
    assert_eq!(event.transport_seq, 1);
    assert_eq!(event.missing_before, 0);
    assert_eq!(event.envelope, valid);
    assert_eq!(publisher.metrics().published, 1);
    assert_eq!(publisher.metrics().dropped, 0);
    assert_eq!(subscriber.metrics().decode_errors, 0);
    assert_eq!(subscriber.metrics().errors, 0);
}

#[test]
fn mismatched_configuration_is_rejected_at_open() {
    let name = unique_name("mismatch");
    let base = TransportConfig::new(4, 4096).expect("config");
    let first = ShmTransport::new(&name, base.clone()).expect("first open");

    // Same name + same config opens the existing service.
    let same = ShmTransport::new(&name, base).expect("identical config must open");
    drop(same);

    // Different capacity (larger and smaller) must fail at open.
    let larger_capacity = ShmTransport::new(&name, TransportConfig::new(8, 4096).expect("config"));
    assert!(
        matches!(larger_capacity, Err(IpcError::Config(_))),
        "larger capacity mismatch must be a Config error"
    );
    let smaller_capacity = ShmTransport::new(&name, TransportConfig::new(2, 4096).expect("config"));
    assert!(
        matches!(smaller_capacity, Err(IpcError::Config(_))),
        "smaller capacity mismatch must be a Config error"
    );

    // Different max_frame_bytes with the same capacity must fail at open.
    let frame_mismatch = ShmTransport::new(&name, TransportConfig::new(4, 8192).expect("config"));
    assert!(
        matches!(frame_mismatch, Err(IpcError::Config(_))),
        "max_frame_bytes mismatch must be a Config error"
    );

    // A different name is an independent service and opens fine.
    let other_name = unique_name("mismatch_other");
    let other = ShmTransport::new(&other_name, TransportConfig::new(2, 512).expect("config"));
    assert!(
        other.is_ok(),
        "different service name must open independently"
    );
    drop(first);
}

#[test]
fn endpoints_are_send_and_outlive_the_transport() {
    fn assert_send<T: Send>() {}
    assert_send::<ShmPublisher>();
    assert_send::<ShmSubscriber>();

    let name = unique_name("outlive");
    let config = TransportConfig::new(8, 4096).expect("config");
    let mut transport = ShmTransport::new(&name, config).expect("transport");
    let mut subscriber = transport.subscriber().expect("subscriber");
    let mut publisher = transport.publisher().expect("publisher");

    // Dropping the factory must not invalidate the already-created endpoints.
    drop(transport);

    // Build all expected envelopes up front (timestamps are captured at
    // construction time) and keep clones for the later comparison.
    let head: Vec<EventEnvelope> = (1..=3u64)
        .map(|sequence| trade_envelope(sequence, &format!("t-{sequence}"), TickSide::Buy))
        .collect();
    let tail: Vec<EventEnvelope> = (4..=8u64)
        .map(|sequence| trade_envelope(sequence, &format!("t-{sequence}"), TickSide::Sell))
        .collect();
    let mut expected = head.clone();
    expected.extend(tail.iter().cloned());

    for envelope in head {
        assert_eq!(
            publisher.publish(envelope).expect("publish"),
            PublishOutcome::Delivered
        );
    }

    // Move the publisher to another thread and keep publishing there.
    let handle = std::thread::spawn(move || {
        for envelope in tail {
            assert_eq!(
                publisher.publish(envelope).expect("publish"),
                PublishOutcome::Delivered
            );
        }
    });

    for (index, envelope) in expected.iter().enumerate() {
        let event = subscriber
            .recv_timeout(Duration::from_secs(2))
            .expect("recv_timeout")
            .expect("event");
        assert_eq!(event.transport_seq, index as u64 + 1);
        assert_eq!(event.missing_before, 0);
        assert_eq!(&event.envelope, envelope);
    }
    handle.join().expect("publisher thread must not panic");
    assert!(subscriber.try_recv().expect("drained").is_none());

    // Shared memory cannot detect peer closure: an idle consumer reports a
    // plain timeout, never a fabricated `Closed`.
    assert!(subscriber
        .recv_timeout(Duration::from_millis(10))
        .expect("idle timeout must be Ok(None)")
        .is_none());
    let metrics = subscriber.metrics();
    assert!(!metrics.closed);
    assert_eq!(metrics.received, 8);
    assert_eq!(metrics.transport_gaps, 0);
    assert_eq!(metrics.errors, 0);
}

#[test]
fn corrupt_frames_are_counted_and_skipped_until_a_valid_one() {
    use iceoryx2::prelude::{
        ipc_threadsafe, BackpressureStrategy, Config as IoxConfig, NodeBuilder, ServiceName,
    };

    let name = unique_name("corrupt");
    let config = TransportConfig::new(8, 4096).expect("config");
    let mut transport = ShmTransport::new(&name, config.clone()).expect("transport");
    let mut subscriber = transport.subscriber().expect("subscriber");

    // Open the same service with raw `iceoryx2` and publish arbitrary bytes,
    // bypassing our encoder so the subscriber's decode path is exercised.
    let node = NodeBuilder::new()
        .config(&IoxConfig::default())
        .create::<ipc_threadsafe::Service>()
        .expect("raw node");
    let service_name = ServiceName::new(&name).expect("service name");
    let service = node
        .service_builder(&service_name)
        .publish_subscribe::<[u8]>()
        .enable_safe_overflow(false)
        .subscriber_max_buffer_size(config.capacity)
        .max_subscribers(1)
        .max_publishers(1)
        .open()
        .expect("open existing quant-ipc service");
    let publisher = service
        .publisher_builder()
        .initial_max_slice_len(config.frame_slot_bytes())
        .max_loaned_samples(1)
        .backpressure_strategy(BackpressureStrategy::DiscardData)
        .create()
        .expect("raw publisher");

    let send_raw = |bytes: &[u8]| {
        let mut sample = publisher.loan_slice(bytes.len()).expect("loan raw frame");
        sample.copy_from_slice(bytes);
        let receivers = sample.send().expect("send raw frame");
        assert!(receivers >= 1, "raw frame must reach the subscriber");
    };

    // Bad magic, then truncated header: both are skipped and counted.
    send_raw(b"garbage-frame");
    send_raw(b"QIPC");
    assert!(subscriber.try_recv().expect("bad frames skipped").is_none());
    let metrics = subscriber.metrics();
    assert_eq!(metrics.received, 0);
    assert_eq!(metrics.decode_errors, 2);
    assert_eq!(metrics.errors, 0);

    // A valid frame decodes normally.
    let first = connection_envelope(1, ConnectionState::Connected);
    let first_frame =
        encode_frame(1, unix_ns_now(), &first, config.max_frame_bytes).expect("frame");
    send_raw(&first_frame);
    let event = subscriber
        .recv_timeout(Duration::from_millis(500))
        .expect("recv_timeout")
        .expect("valid event after corrupt frames");
    assert_eq!(event.transport_seq, 1);
    assert_eq!(event.missing_before, 0);
    assert_eq!(event.envelope, first);

    // Another corrupt frame followed by a frame with a skipped sequence.
    send_raw(&[0xff; 64]);
    let second = trade_envelope(5, "after-corrupt", TickSide::Sell);
    let second_frame =
        encode_frame(5, unix_ns_now(), &second, config.max_frame_bytes).expect("frame");
    send_raw(&second_frame);
    let event = subscriber
        .recv_timeout(Duration::from_millis(500))
        .expect("recv_timeout")
        .expect("second valid event");
    assert_eq!(event.transport_seq, 5);
    assert_eq!(event.missing_before, 3);
    assert_eq!(event.envelope, second);

    let metrics = subscriber.metrics();
    assert_eq!(metrics.received, 2);
    assert_eq!(metrics.decode_errors, 3);
    assert_eq!(metrics.transport_gaps, 1);
    assert_eq!(metrics.missing_events, 3);
    assert_eq!(metrics.errors, 0);

    drop(publisher);
    drop(service);
    drop(node);
}
