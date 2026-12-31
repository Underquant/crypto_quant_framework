//! Gateway configuration shared by all venue adapters.
//!
//! All values are validated on load; a configuration never silently falls back
//! to an unsafe default (for example a zero-capacity queue or zero timeout).

use serde::{Deserialize, Serialize};

use crate::error::{GatewayError, Result};

/// Default bounded queue capacity for downstream market events.
pub const DEFAULT_QUEUE_CAPACITY: usize = 4096;
/// Default WebSocket maximum message size (16 MiB).
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Bounded queue settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    /// Maximum number of queued events. Must be greater than zero.
    pub capacity: usize,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_QUEUE_CAPACITY,
        }
    }
}

/// Reconnect / retry backoff settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconnectConfig {
    /// First retry delay in milliseconds.
    pub initial_delay_ms: u64,
    /// Upper bound for any single retry delay in milliseconds.
    pub max_delay_ms: u64,
    /// Integer multiplier applied per attempt (>= 1).
    pub multiplier: u32,
    /// Symmetric jitter in basis points (0..=5000); 200 = +/-2%.
    pub jitter_bps: u16,
    /// Maximum number of consecutive attempts before giving up; `None` = unlimited.
    pub max_attempts: Option<u32>,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            initial_delay_ms: 250,
            max_delay_ms: 30_000,
            multiplier: 2,
            jitter_bps: 200,
            max_attempts: None,
        }
    }
}

/// Heartbeat / staleness supervision settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatConfig {
    /// Interval between client-initiated pings (for venues that require them).
    pub ping_interval_ms: u64,
    /// Silence after which the connection is considered stale and reconnected.
    pub stale_after_ms: u64,
    /// Time allowed for a pong to arrive after a ping was sent.
    pub pong_timeout_ms: u64,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            ping_interval_ms: 15_000,
            stale_after_ms: 30_000,
            pong_timeout_ms: 5_000,
        }
    }
}

/// Token-bucket rate limit settings (weights per minute).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    /// Burst capacity in weight units.
    pub capacity: u32,
    /// Sustained refill in weight units per minute.
    pub refill_per_minute: u32,
}

impl RateLimitConfig {
    /// Binance USD-M public REST default budget (2400 weight/min per IP).
    #[must_use]
    pub const fn binance_usdm_default() -> Self {
        Self {
            capacity: 2400,
            refill_per_minute: 2400,
        }
    }

    /// Hyperliquid `/info` public default budget (1200 weight/min per IP).
    #[must_use]
    pub const fn hyperliquid_default() -> Self {
        Self {
            capacity: 1200,
            refill_per_minute: 1200,
        }
    }
}

/// Top-level gateway configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GatewayConfig {
    pub queue: QueueConfig,
    pub reconnect: ReconnectConfig,
    pub heartbeat: HeartbeatConfig,
    pub rest_rate_limit: RateLimitConfig,
    /// Maximum accepted WebSocket message size in bytes.
    pub max_message_bytes: usize,
    /// Maximum number of deltas buffered while a REST snapshot is in flight.
    pub max_buffered_deltas: usize,
    /// Minimum delay between two snapshot recovery attempts for one symbol.
    pub resnapshot_cooldown_ms: u64,
    /// Socket read timeout applied to transport reads.
    pub read_timeout_ms: u64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            queue: QueueConfig::default(),
            reconnect: ReconnectConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            rest_rate_limit: RateLimitConfig::binance_usdm_default(),
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            max_buffered_deltas: 4096,
            resnapshot_cooldown_ms: 1_000,
            read_timeout_ms: 10_000,
        }
    }
}

impl GatewayConfig {
    /// Parse and validate a JSON configuration document.
    pub fn from_json_str(json: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(json)
            .map_err(|error| GatewayError::Config(format!("invalid JSON config: {error}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Reject nonsensical settings instead of silently clamping them.
    pub fn validate(&self) -> Result<()> {
        if self.queue.capacity == 0 {
            return Err(GatewayError::Config(
                "queue.capacity must be greater than zero".into(),
            ));
        }
        if self.max_buffered_deltas == 0 {
            return Err(GatewayError::Config(
                "max_buffered_deltas must be greater than zero".into(),
            ));
        }
        if self.max_message_bytes < 1024 {
            return Err(GatewayError::Config(
                "max_message_bytes must be at least 1024".into(),
            ));
        }
        if self.read_timeout_ms == 0 {
            return Err(GatewayError::Config(
                "read_timeout_ms must be greater than zero".into(),
            ));
        }
        let reconnect = &self.reconnect;
        if reconnect.initial_delay_ms == 0 || reconnect.max_delay_ms == 0 {
            return Err(GatewayError::Config(
                "reconnect delays must be greater than zero".into(),
            ));
        }
        if reconnect.initial_delay_ms > reconnect.max_delay_ms {
            return Err(GatewayError::Config(
                "reconnect.initial_delay_ms must not exceed max_delay_ms".into(),
            ));
        }
        if reconnect.multiplier < 1 {
            return Err(GatewayError::Config(
                "reconnect.multiplier must be at least 1".into(),
            ));
        }
        if reconnect.jitter_bps > 5_000 {
            return Err(GatewayError::Config(
                "reconnect.jitter_bps must be at most 5000".into(),
            ));
        }
        if reconnect.max_attempts == Some(0) {
            return Err(GatewayError::Config(
                "reconnect.max_attempts must be at least 1 when set".into(),
            ));
        }
        let heartbeat = &self.heartbeat;
        if heartbeat.ping_interval_ms == 0
            || heartbeat.stale_after_ms == 0
            || heartbeat.pong_timeout_ms == 0
        {
            return Err(GatewayError::Config(
                "heartbeat intervals must be greater than zero".into(),
            ));
        }
        if heartbeat.ping_interval_ms >= heartbeat.stale_after_ms {
            return Err(GatewayError::Config(
                "heartbeat.ping_interval_ms must be less than stale_after_ms".into(),
            ));
        }
        let rate = &self.rest_rate_limit;
        if rate.capacity == 0 || rate.refill_per_minute == 0 {
            return Err(GatewayError::Config(
                "rest_rate_limit capacity and refill_per_minute must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}
