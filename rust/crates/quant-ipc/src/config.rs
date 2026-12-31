//! Transport configuration shared by all backends.

use std::time::Duration;

use crate::error::{IpcError, Result};

/// Smallest encodable frame (header plus an empty payload).
pub const MIN_FRAME_BYTES: usize = 64;
/// Upper bound on a single encoded event payload (16 MiB).
pub const MAX_FRAME_BYTES_LIMIT: usize = 16 * 1024 * 1024;
/// Default bounded queue / subscriber-buffer capacity.
///
/// Shared memory preallocates roughly `capacity * frame_slot_bytes` per
/// publisher, so the default keeps that footprint around 34 MiB
/// (256 * (128 KiB + 28 B)).
pub const DEFAULT_CAPACITY: usize = 256;
/// Default maximum encoded event payload size (128 KiB; a 1000-level
/// snapshot encodes to roughly 64 KiB with MessagePack).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 128 * 1024;
/// Default timeout used when a UDS producer connects to a subscriber socket.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration shared by the ring, shared-memory and UDS transports.
///
/// `capacity` is the number of complete event frames that may be buffered
/// between producer and consumer. `max_frame_bytes` bounds the encoded
/// `EventEnvelope` payload (the 28-byte wire header is extra). When a
/// producer cannot enqueue an event because the buffer is full, the event is
/// dropped, **counted** in `dropped`, and its transport sequence number is
/// skipped so the consumer observes a sequence gap instead of silent loss.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportConfig {
    /// Number of events buffered between producer and consumer.
    pub capacity: usize,
    /// Maximum encoded `EventEnvelope` payload in bytes.
    pub max_frame_bytes: usize,
    /// Maximum time `UdsPublisher::connect` waits for the socket to appear.
    pub connect_timeout: Duration,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_CAPACITY,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

impl TransportConfig {
    /// Construct and validate a configuration.
    pub fn new(capacity: usize, max_frame_bytes: usize) -> Result<Self> {
        let config = Self {
            capacity,
            max_frame_bytes,
            ..Self::default()
        };
        config.validate()?;
        Ok(config)
    }

    /// Override the UDS connect timeout.
    #[must_use]
    pub const fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Validate invariants (non-zero capacity, bounded frame size, non-zero timeout).
    pub fn validate(&self) -> Result<()> {
        if self.capacity == 0 {
            return Err(IpcError::Config(
                "transport capacity must be greater than zero".into(),
            ));
        }
        if self.max_frame_bytes < MIN_FRAME_BYTES {
            return Err(IpcError::Config(format!(
                "max_frame_bytes {0} is below the minimum of {MIN_FRAME_BYTES}",
                self.max_frame_bytes
            )));
        }
        if self.max_frame_bytes > MAX_FRAME_BYTES_LIMIT {
            return Err(IpcError::Config(format!(
                "max_frame_bytes {0} exceeds the limit of {MAX_FRAME_BYTES_LIMIT}",
                self.max_frame_bytes
            )));
        }
        if self.connect_timeout.is_zero() {
            return Err(IpcError::Config(
                "connect_timeout must be greater than zero".into(),
            ));
        }
        Ok(())
    }

    /// Total shared-memory frame budget (`header + max_frame_bytes`).
    #[must_use]
    pub fn frame_slot_bytes(&self) -> usize {
        crate::frame::FRAME_HEADER_LEN + self.max_frame_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let config = TransportConfig::default();
        config.validate().expect("default config valid");
        assert_eq!(config.capacity, DEFAULT_CAPACITY);
        assert_eq!(config.max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
    }

    #[test]
    fn zero_capacity_and_oversized_frames_are_rejected() {
        assert!(matches!(
            TransportConfig::new(0, DEFAULT_MAX_FRAME_BYTES),
            Err(IpcError::Config(_))
        ));
        assert!(matches!(
            TransportConfig::new(8, MIN_FRAME_BYTES - 1),
            Err(IpcError::Config(_))
        ));
        assert!(matches!(
            TransportConfig::new(8, MAX_FRAME_BYTES_LIMIT + 1),
            Err(IpcError::Config(_))
        ));
    }

    #[test]
    fn zero_connect_timeout_is_rejected() {
        let config = TransportConfig::default().with_connect_timeout(Duration::ZERO);
        assert!(matches!(config.validate(), Err(IpcError::Config(_))));
    }
}
