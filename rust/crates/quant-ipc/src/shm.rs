//! Cross-process shared-memory transport backed by `iceoryx2` 0.11.
//!
//! The transport maps one [`ShmTransport`] to one `iceoryx2` publish-subscribe
//! service named after the transport `name`:
//!
//! - A fixed-size slice service (`publish_subscribe::<[u8]>()`) carries the
//!   complete `quant-ipc` wire frame (`header || MessagePack envelope`).
//! - Safe overflow is disabled and the subscriber buffer is sized to
//!   [`TransportConfig::capacity`], so the channel is a bounded queue.
//! - The publisher uses [`BackpressureStrategy::DiscardData`]: when the
//!   subscriber buffer is full the newest frame is discarded (never blocks)
//!   and the transport reports [`PublishOutcome::Dropped`] with
//!   [`DropReason::QueueFull`]. The dropped frame's transport sequence number
//!   is skipped, so the consumer observes the loss as a sequence gap.
//! - The service is created with attributes recording the transport protocol
//!   version, `capacity` and `max_frame_bytes`. Opening a service with a
//!   different [`TransportConfig`] than the one that created it fails with
//!   [`IpcError::Config`] (or [`IpcError::Backend`] if `iceoryx2` rejects the
//!   open first), so producer and consumer always agree on the wire budget.
//!
//! # Process model
//!
//! Both processes must use the same transport `name` and an identical
//! [`TransportConfig`]. Different names simply address different, independent
//! services (no error, no communication). A process can call
//! [`Transport::publisher`] or [`Transport::subscriber`]; the subscriber must
//! exist before the publisher publishes for frames to be delivered
//! (`iceoryx2` only delivers to already-created subscribers; even in the same
//! process). Each endpoint keeps an `Arc` handle to the service alive, so the
//! endpoints remain valid after the [`ShmTransport`] value is dropped.
//!
//! # Limitations
//!
//! - `iceoryx2` publish-subscribe cannot detect peer closure, so
//!   [`TransportSubscriber::recv_timeout`] returns `Ok(None)` on timeout and
//!   never fabricates [`IpcError::Closed`].
//! - Dropped-event counters live in the producer process; the consumer only
//!   observes skipped transport sequence numbers (`missing_before`,
//!   `transport_gaps`, `missing_events`).
//! - The publisher preallocates roughly
//!   `(capacity + subscriber_max_borrowed_samples + 1) * frame_slot_bytes`
//!   of shared memory (with `subscriber_max_borrowed_samples` defaulting to 2
//!   in the `iceoryx2` default configuration), plus small per-service
//!   management segments.
//! - `ipc_threadsafe::Service` is used instead of `ipc::Service`: the latter
//!   uses a single-threaded `Rc`-based policy that makes ports `!Send`, while
//!   the transport traits require `Send` endpoints.

use std::sync::Arc;
use std::time::{Duration, Instant};

use iceoryx2::config::Config as IoxConfig;
use iceoryx2::node::{Node, NodeBuilder};
use iceoryx2::port::publisher::Publisher as IoxPublisherPort;
use iceoryx2::port::subscriber::Subscriber as IoxSubscriberPort;
use iceoryx2::port::{LoanError, SendError};
use iceoryx2::prelude::{ipc_threadsafe, BackpressureStrategy, ServiceName};
use iceoryx2::service::attribute::{AttributeKey, AttributeValue, AttributeVerifier};
use iceoryx2::service::builder::publish_subscribe::{
    PublishSubscribeOpenError, PublishSubscribeOpenOrCreateError,
};
use iceoryx2::service::port_factory::publish_subscribe::PortFactory as IoxPortFactory;
use quant_events::EventEnvelope;

use crate::config::TransportConfig;
use crate::error::{IpcError, Result};
use crate::frame::{decode_frame, encode_frame, unix_ns_now};
use crate::metrics::{MetricsHandle, TransportMetrics};
use crate::transport::{
    DropReason, PublishOutcome, ReceivedEvent, SequenceTracker, Transport, TransportKind,
    TransportPublisher, TransportSubscriber,
};

/// `iceoryx2` service variant with a mutex-protected thread-safety policy.
///
/// `ipc::Service` uses a single-threaded `Rc`-based policy, which makes
/// `Publisher`/`Subscriber` `!Send`; `ipc_threadsafe::Service` speaks the same
/// inter-process protocol but yields `Send + Sync` ports as the transport
/// traits require.
type IoxService = ipc_threadsafe::Service;
type IoxPublisher = IoxPublisherPort<IoxService, [u8], ()>;
type IoxSubscriber = IoxSubscriberPort<IoxService, [u8], ()>;
type IoxServiceFactory = IoxPortFactory<IoxService, [u8], ()>;
type IoxNode = Node<IoxService>;

/// Value of the `transport` service attribute identifying this protocol.
const TRANSPORT_ATTRIBUTE: &str = "quant-ipc-shm-v1";
/// Service attribute key holding [`TransportConfig::capacity`].
const CAPACITY_ATTRIBUTE: &str = "capacity";
/// Service attribute key holding [`TransportConfig::max_frame_bytes`].
const MAX_FRAME_BYTES_ATTRIBUTE: &str = "max_frame_bytes";
/// Poll interval used while `recv_timeout` waits for a frame.
const RECV_POLL_INTERVAL: Duration = Duration::from_micros(100);

fn attribute_key(key: &str) -> Result<AttributeKey> {
    AttributeKey::try_from(key).map_err(|error| {
        IpcError::Config(format!("invalid iceoryx2 attribute key {key:?}: {error}"))
    })
}

fn attribute_value(value: &str) -> Result<AttributeValue> {
    AttributeValue::try_from(value).map_err(|error| {
        IpcError::Config(format!(
            "invalid iceoryx2 attribute value {value:?}: {error}"
        ))
    })
}

/// Build the attribute requirements that pin a service to `config`.
///
/// On creation the required attributes become the service attributes; on open
/// `iceoryx2` verifies that the existing service carries the same values.
fn service_attributes(config: &TransportConfig) -> Result<AttributeVerifier> {
    let transport_key = attribute_key("transport")?;
    let transport_value = attribute_value(TRANSPORT_ATTRIBUTE)?;
    let capacity_key = attribute_key(CAPACITY_ATTRIBUTE)?;
    let capacity_value = attribute_value(&config.capacity.to_string())?;
    let max_frame_key = attribute_key(MAX_FRAME_BYTES_ATTRIBUTE)?;
    let max_frame_value = attribute_value(&config.max_frame_bytes.to_string())?;

    AttributeVerifier::new()
        .require(&transport_key, &transport_value)
        .and_then(|verifier| verifier.require(&capacity_key, &capacity_value))
        .and_then(|verifier| verifier.require(&max_frame_key, &max_frame_value))
        .map_err(|error| {
            IpcError::Config(format!(
                "failed to build shared-memory service attributes: {error:?}"
            ))
        })
}

fn map_open_error(name: &str, error: &PublishSubscribeOpenOrCreateError) -> IpcError {
    match error {
        PublishSubscribeOpenOrCreateError::PublishSubscribeOpenError(open_error) => match open_error
        {
            PublishSubscribeOpenError::IncompatibleAttributes
            | PublishSubscribeOpenError::DoesNotSupportRequestedMinBufferSize
            | PublishSubscribeOpenError::DoesNotSupportRequestedAmountOfPublishers
            | PublishSubscribeOpenError::DoesNotSupportRequestedAmountOfSubscribers
            | PublishSubscribeOpenError::IncompatibleOverflowBehavior
            | PublishSubscribeOpenError::IncompatibleTypes
            | PublishSubscribeOpenError::IncompatibleMessagingPattern => IpcError::Config(format!(
                "shared-memory service {name:?} exists with an incompatible configuration or protocol: {open_error:?}"
            )),
            _ => IpcError::Backend(format!(
                "failed to open shared-memory service {name:?}: {open_error:?}"
            )),
        },
        other => IpcError::Backend(format!(
            "failed to open or create shared-memory service {name:?}: {other:?}"
        )),
    }
}

/// Shared-memory transport factory backed by an `iceoryx2` service.
///
/// Opening a transport creates (or opens) the named service with the supplied
/// [`TransportConfig`]. Both producer and consumer processes must pass the same
/// `name` and an identical configuration; a mismatched configuration fails at
/// open time, while a mismatched name yields an independent service.
#[derive(Debug)]
pub struct ShmTransport {
    name: String,
    config: TransportConfig,
    service: Arc<IoxServiceFactory>,
    /// Keeps the `iceoryx2` node alive for as long as the transport exists.
    _node: IoxNode,
    publisher_claimed: bool,
    subscriber_claimed: bool,
}

impl ShmTransport {
    /// Open or create a shared-memory service.
    ///
    /// Fails with [`IpcError::Config`] when `config` is invalid, `name` is
    /// empty or not a valid `iceoryx2` service name, or an existing service
    /// with the same `name` was created with a different [`TransportConfig`].
    /// All other `iceoryx2` failures surface as [`IpcError::Backend`].
    pub fn new(name: &str, config: TransportConfig) -> Result<Self> {
        config.validate()?;
        if name.is_empty() {
            return Err(IpcError::Config(
                "shared-memory service name must not be empty".into(),
            ));
        }
        let service_name = ServiceName::new(name).map_err(|error| {
            IpcError::Config(format!(
                "invalid shared-memory service name {name:?}: {error}"
            ))
        })?;
        let verifier = service_attributes(&config)?;

        let node = NodeBuilder::new()
            .config(&IoxConfig::default())
            .create::<IoxService>()
            .map_err(|error| {
                IpcError::Backend(format!(
                    "failed to create iceoryx2 node for service {name:?}: {error:?}"
                ))
            })?;

        let service = node
            .service_builder(&service_name)
            .publish_subscribe::<[u8]>()
            .enable_safe_overflow(false)
            .subscriber_max_buffer_size(config.capacity)
            .max_subscribers(1)
            .max_publishers(1)
            .open_or_create_with_attributes(&verifier)
            .map_err(|error| map_open_error(name, &error))?;

        Ok(Self {
            name: name.to_owned(),
            config,
            service: Arc::new(service),
            _node: node,
            publisher_claimed: false,
            subscriber_claimed: false,
        })
    }

    /// Configured transport parameters this service was opened with.
    #[must_use]
    pub fn config(&self) -> &TransportConfig {
        &self.config
    }
}

/// Shared-memory publisher endpoint.
#[derive(Debug)]
pub struct ShmPublisher {
    name: String,
    publisher: IoxPublisher,
    /// Keeps the `iceoryx2` service alive if the owning transport is dropped.
    _service: Arc<IoxServiceFactory>,
    config: TransportConfig,
    next_seq: u64,
    metrics: MetricsHandle,
}

/// Shared-memory subscriber endpoint.
#[derive(Debug)]
pub struct ShmSubscriber {
    name: String,
    subscriber: IoxSubscriber,
    /// Keeps the `iceoryx2` service alive if the owning transport is dropped.
    _service: Arc<IoxServiceFactory>,
    config: TransportConfig,
    tracker: SequenceTracker,
    metrics: MetricsHandle,
}

impl Transport for ShmTransport {
    type Publisher = ShmPublisher;
    type Subscriber = ShmSubscriber;

    fn kind(&self) -> TransportKind {
        TransportKind::SharedMemory
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn publisher(&mut self) -> Result<Self::Publisher> {
        if self.publisher_claimed {
            return Err(IpcError::AlreadyClaimed(format!(
                "shared-memory publisher for service {:?}",
                self.name
            )));
        }
        let publisher = self
            .service
            .publisher_builder()
            .initial_max_slice_len(self.config.frame_slot_bytes())
            .max_loaned_samples(1)
            .backpressure_strategy(BackpressureStrategy::DiscardData)
            .create()
            .map_err(|error| {
                IpcError::Backend(format!(
                    "failed to create publisher for shared-memory service {:?}: {error:?}",
                    self.name
                ))
            })?;
        self.publisher_claimed = true;
        Ok(ShmPublisher {
            name: self.name.clone(),
            publisher,
            _service: Arc::clone(&self.service),
            config: self.config.clone(),
            next_seq: 1,
            metrics: MetricsHandle::new(self.config.capacity),
        })
    }

    fn subscriber(&mut self) -> Result<Self::Subscriber> {
        if self.subscriber_claimed {
            return Err(IpcError::AlreadyClaimed(format!(
                "shared-memory subscriber for service {:?}",
                self.name
            )));
        }
        let subscriber = self
            .service
            .subscriber_builder()
            .buffer_size(self.config.capacity)
            .create()
            .map_err(|error| {
                IpcError::Backend(format!(
                    "failed to create subscriber for shared-memory service {:?}: {error:?}",
                    self.name
                ))
            })?;
        self.subscriber_claimed = true;
        Ok(ShmSubscriber {
            name: self.name.clone(),
            subscriber,
            _service: Arc::clone(&self.service),
            config: self.config.clone(),
            tracker: SequenceTracker::default(),
            metrics: MetricsHandle::new(self.config.capacity),
        })
    }
}

impl TransportPublisher for ShmPublisher {
    fn publish(&mut self, envelope: EventEnvelope) -> Result<PublishOutcome> {
        // Validate before touching the sequence counter or shared memory.
        envelope.validate()?;
        let seq = self.next_seq;
        let frame = encode_frame(seq, unix_ns_now(), &envelope, self.config.max_frame_bytes)?;
        // From here on the sequence number is consumed even if the frame is
        // dropped, so the consumer can observe the gap.
        self.next_seq = self.next_seq.saturating_add(1);
        let frame_len = frame.len();

        let mut sample = match self.publisher.loan_slice(frame_len) {
            Ok(sample) => sample,
            Err(LoanError::OutOfMemory | LoanError::ExceedsMaxLoans) => {
                // The publisher's preallocated pool is exhausted, which in
                // practice means the subscriber queue is holding every chunk.
                self.metrics.record_dropped();
                return Ok(PublishOutcome::Dropped(DropReason::QueueFull));
            }
            Err(LoanError::ExceedsMaxLoanSize) => {
                // Configuration bug: the frame fits `max_frame_bytes` (and
                // therefore `frame_slot_bytes`), so the publisher slice budget
                // is smaller than what the service was opened with.
                return Err(IpcError::FrameTooLarge {
                    size: frame_len,
                    max: self.config.frame_slot_bytes(),
                });
            }
            Err(error @ LoanError::InternalFailure) => {
                self.metrics.record_error();
                self.metrics.record_dropped();
                return Err(IpcError::Backend(format!(
                    "iceoryx2 loan failed for shared-memory service {:?}: {error:?}",
                    self.name
                )));
            }
        };
        sample.copy_from_slice(&frame);

        match sample.send() {
            Ok(receivers) if receivers > 0 => {
                self.metrics.record_published(frame_len);
                Ok(PublishOutcome::Delivered)
            }
            Ok(_) => {
                // `BackpressureStrategy::DiscardData` makes `iceoryx2` drop the
                // frame silently when the subscriber queue is full (or when no
                // subscriber is connected) and report zero receivers. Count it
                // as a queue-full drop so the skipped sequence surfaces as a
                // gap instead of silent loss.
                self.metrics.record_dropped();
                Ok(PublishOutcome::Dropped(DropReason::QueueFull))
            }
            Err(
                SendError::UnableToDeliver
                | SendError::LoanError(LoanError::OutOfMemory | LoanError::ExceedsMaxLoans),
            ) => {
                self.metrics.record_dropped();
                Ok(PublishOutcome::Dropped(DropReason::QueueFull))
            }
            Err(SendError::LoanError(LoanError::ExceedsMaxLoanSize)) => {
                Err(IpcError::FrameTooLarge {
                    size: frame_len,
                    max: self.config.frame_slot_bytes(),
                })
            }
            Err(error) => {
                self.metrics.record_error();
                self.metrics.record_dropped();
                Err(IpcError::Backend(format!(
                    "iceoryx2 send failed for shared-memory service {:?}: {error:?}",
                    self.name
                )))
            }
        }
    }

    fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }

    fn kind(&self) -> TransportKind {
        TransportKind::SharedMemory
    }
}

impl ShmSubscriber {
    /// Receive the next decodable frame, skipping frames that fail decoding.
    fn receive_next(&mut self) -> Result<Option<ReceivedEvent>> {
        loop {
            match self.subscriber.receive() {
                Ok(None) => return Ok(None),
                Ok(Some(sample)) => {
                    let bytes: &[u8] = &sample;
                    match decode_frame(bytes, self.config.max_frame_bytes) {
                        Ok((header, envelope)) => {
                            let frame_len = bytes.len();
                            let missing_before =
                                self.tracker.observe(header.transport_seq, &self.metrics);
                            let receive_unix_ns = unix_ns_now();
                            self.metrics.record_received(frame_len);
                            return Ok(Some(ReceivedEvent {
                                transport_seq: header.transport_seq,
                                sent_unix_ns: header.sent_unix_ns,
                                receive_unix_ns,
                                missing_before,
                                envelope,
                            }));
                        }
                        Err(_error) => {
                            // Corrupt or oversize frame: count it and keep
                            // draining until a valid frame or an empty queue.
                            self.metrics.record_decode_error();
                        }
                    }
                }
                Err(error) => {
                    self.metrics.record_error();
                    return Err(IpcError::Backend(format!(
                        "iceoryx2 receive failed for shared-memory service {:?}: {error:?}",
                        self.name
                    )));
                }
            }
        }
    }
}

impl TransportSubscriber for ShmSubscriber {
    fn try_recv(&mut self) -> Result<Option<ReceivedEvent>> {
        self.receive_next()
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<ReceivedEvent>> {
        if timeout.is_zero() {
            return self.receive_next();
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self.receive_next()? {
                return Ok(Some(event));
            }
            let now = Instant::now();
            if now >= deadline {
                // Shared memory cannot detect peer closure: report a plain
                // timeout instead of a fabricated `Closed`.
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(RECV_POLL_INTERVAL));
        }
    }

    fn metrics(&self) -> TransportMetrics {
        self.metrics.snapshot()
    }

    fn kind(&self) -> TransportKind {
        TransportKind::SharedMemory
    }
}
