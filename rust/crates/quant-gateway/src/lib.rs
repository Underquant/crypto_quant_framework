//! Shared public market-data gateway infrastructure for the Rust quant engine.
//!
//! P2 establishes one venue-agnostic foundation that every market-data adapter
//! builds on:
//!
//! - [`config`]: validated gateway configuration (no silent unsafe defaults);
//! - [`queue`]: bounded event queue that counts drops instead of hiding them;
//! - [`backoff`]: deterministic exponential backoff with integer jitter;
//! - [`rate_limit`]: weight-based token bucket with HTTP 429 penalties;
//! - [`connection`]: heartbeat/staleness state machine emitting
//!   [`quant_events::ConnectionStateEvent`] transitions.
//!
//! Scope is **public market data only**: no module in this crate reads API keys,
//! private keys, or signs requests.

#![forbid(unsafe_code)]

pub mod backoff;
pub mod config;
pub mod connection;
pub mod error;
pub mod queue;
pub mod rate_limit;

#[cfg(feature = "testkit")]
pub mod testkit;

pub use backoff::ExponentialBackoff;
pub use config::{GatewayConfig, HeartbeatConfig, QueueConfig, RateLimitConfig, ReconnectConfig};
pub use connection::ConnectionMonitor;
pub use error::{GatewayError, Result};
pub use queue::{bounded_event_queue, EventPublisher, EventSubscriber, PublishError, QueueMetrics};
pub use rate_limit::{parse_retry_after_ms, parse_used_weight, TokenBucket};
