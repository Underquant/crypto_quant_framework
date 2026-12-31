//! Unified error type for gateway infrastructure and venue adapters.
//!
//! Errors never panic; transport/protocol/rate-limit conditions are surfaced so
//! supervisors can decide between reconnecting, resynchronising, or backing off.

use quant_core::QuantError;

/// Result alias used across gateway crates.
pub type Result<T> = std::result::Result<T, GatewayError>;

/// Errors raised by gateway infrastructure and venue adapters.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("gateway configuration error: {0}")]
    Config(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("rate limited; retry after {retry_after_ms} ms")]
    RateLimited { retry_after_ms: u64 },

    #[error("event queue is full (capacity {capacity}); {dropped} events dropped so far")]
    QueueFull { capacity: usize, dropped: u64 },

    #[error("event queue is closed")]
    QueueClosed,

    #[error("heartbeat timeout after {silent_ms} ms without traffic (limit {timeout_ms} ms)")]
    HeartbeatTimeout { silent_ms: u64, timeout_ms: u64 },

    #[error("order book desynchronised: {0}")]
    Desync(String),

    #[error(transparent)]
    Quant(#[from] QuantError),
}

impl GatewayError {
    /// Build a transport error from any displayable error.
    pub fn transport(error: impl std::fmt::Display) -> Self {
        Self::Transport(error.to_string())
    }

    /// Build a protocol error from any displayable error.
    pub fn protocol(error: impl std::fmt::Display) -> Self {
        Self::Protocol(error.to_string())
    }
}
