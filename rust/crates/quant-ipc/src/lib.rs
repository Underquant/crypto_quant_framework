//! `quant-ipc` — IPC transports and signal suppression for the Rust quant engine (P3).
//!
//! Three interchangeable transports implement the same
//! [`TransportPublisher`] / [`TransportSubscriber`] contract:
//!
//! - [`RingTransport`]: in-process bounded SPSC ring (`rtrb`), zero-copy.
//! - [`ShmTransport`]: cross-process shared memory via `iceoryx2`.
//! - [`UdsTransport`]: cross-process Unix domain socket fallback.
//!
//! Every transport assigns a transport sequence number *before* enqueueing an
//! event. Producer drops are counted in [`TransportMetrics::dropped`], and the
//! skipped sequence number surfaces at the consumer as
//! [`ReceivedEvent::missing_before`], which [`SignalGate`] turns into a global
//! `TransportGap` suppression. Drops are therefore never silent.

#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod frame;
pub mod gate;
pub mod metrics;
pub mod ring;
pub mod shm;
pub mod transport;
pub mod uds;

#[cfg(test)]
mod test_support;

pub use config::{
    TransportConfig, DEFAULT_CAPACITY, DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_FRAME_BYTES,
    MAX_FRAME_BYTES_LIMIT, MIN_FRAME_BYTES,
};
pub use error::{IpcError, Result};
pub use frame::{
    decode_envelope, decode_frame, encode_envelope, encode_frame, envelope_from_event,
    timestamp_from_unix_ns, unix_ns_now, FrameHeader, WireFrame, FRAME_HEADER_LEN,
    FRAME_KIND_EVENT, FRAME_MAGIC, FRAME_VERSION,
};
pub use gate::{GateTransition, SignalDecision, SignalGate, SignalGateConfig, SuppressionReason};
pub use metrics::{MetricsHandle, TransportMetrics};
pub use ring::{RingPublisher, RingSubscriber, RingTransport};
pub use shm::{ShmPublisher, ShmSubscriber, ShmTransport};
pub use transport::{
    DropReason, PublishOutcome, ReceivedEvent, Transport, TransportKind, TransportPublisher,
    TransportSubscriber,
};
pub use uds::{UdsPublisher, UdsSubscriber, UdsTransport};
