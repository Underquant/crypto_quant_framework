//! Error types for the IPC layer.

use quant_events::QuantError;

/// Result alias used across `quant-ipc`.
pub type Result<T> = std::result::Result<T, IpcError>;

/// Every failure mode of an IPC transport or the signal gate.
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    /// Invalid configuration value or endpoint mode.
    #[error("ipc configuration error: {0}")]
    Config(String),
    /// Operating-system I/O failure (UDS socket/file operations).
    #[error("ipc io error: {0}")]
    Io(#[from] std::io::Error),
    /// An event could not be serialized into a transport frame.
    #[error("ipc encode error: {0}")]
    Encode(String),
    /// A transport frame or event payload could not be decoded.
    #[error("ipc decode error: {0}")]
    Decode(String),
    /// The peer closed the transport and buffered events are exhausted.
    #[error("ipc transport closed")]
    Closed,
    /// The requested endpoint has already been handed out.
    #[error("ipc endpoint already claimed: {0}")]
    AlreadyClaimed(String),
    /// A blocking receive timed out without an event.
    #[error("ipc receive timed out")]
    Timeout,
    /// Wire protocol violation (bad magic/version/header/length).
    #[error("ipc protocol error: {0}")]
    Protocol(String),
    /// Shared-memory backend failure reported by `iceoryx2`.
    #[error("ipc shared-memory backend error: {0}")]
    Backend(String),
    /// The transport is not available on this platform or build.
    #[error("ipc transport unavailable: {0}")]
    Unavailable(String),
    /// An event envelope failed `EventEnvelope::validate` before send or after receive.
    #[error("ipc event validation failed: {0}")]
    InvalidEvent(#[from] QuantError),
    /// Encoded frame exceeds the configured `max_frame_bytes`.
    #[error("ipc frame too large: {size} bytes exceeds limit of {max} bytes")]
    FrameTooLarge { size: usize, max: usize },
}
