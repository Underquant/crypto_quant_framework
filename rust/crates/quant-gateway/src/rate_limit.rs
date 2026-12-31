//! Weight-based token bucket for public REST rate limits.
//!
//! Weights are integer units (Binance `weight`, Hyperliquid request weight).
//! Tokens are tracked in milli-units to avoid floating point entirely.

use std::time::Duration;

use tokio::time::Instant;

use crate::config::RateLimitConfig;
use crate::error::{GatewayError, Result};

const MILLI: u64 = 1_000;
const WINDOW_MS: u64 = 60_000;

/// Token bucket with optional server-driven penalty (HTTP 429 / `Retry-After`).
#[derive(Debug)]
pub struct TokenBucket {
    capacity: u32,
    refill_per_minute: u32,
    tokens_milli: u64,
    last_refill: Instant,
    penalized_until: Option<Instant>,
}

impl TokenBucket {
    /// Create a bucket filled to capacity.
    #[must_use]
    pub fn new(config: &RateLimitConfig) -> Self {
        Self {
            capacity: config.capacity,
            refill_per_minute: config.refill_per_minute,
            tokens_milli: u64::from(config.capacity) * MILLI,
            last_refill: Instant::now(),
            penalized_until: None,
        }
    }

    /// Configured burst capacity in weight units.
    #[must_use]
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Available weight units, rounded down.
    pub fn available(&mut self) -> u32 {
        self.refill(Instant::now());
        u32::try_from(self.tokens_milli / MILLI).unwrap_or(u32::MAX)
    }

    /// Try to spend `cost` weight immediately.
    pub fn try_acquire(&mut self, cost: u32) -> bool {
        let now = Instant::now();
        if self.is_penalized_at(now) {
            return false;
        }
        self.refill(now);
        let needed = u64::from(cost) * MILLI;
        if self.tokens_milli >= needed {
            self.tokens_milli -= needed;
            true
        } else {
            false
        }
    }

    /// Wait until `cost` weight can be spent, then spend it.
    pub async fn acquire(&mut self, cost: u32) -> Result<()> {
        if cost == 0 {
            return Ok(());
        }
        if cost > self.capacity {
            return Err(GatewayError::Config(format!(
                "requested weight {cost} exceeds bucket capacity {}",
                self.capacity
            )));
        }
        loop {
            if self.try_acquire(cost) {
                return Ok(());
            }
            let wait = self
                .wait_time(cost)
                .unwrap_or(Duration::from_millis(100))
                .max(Duration::from_millis(1));
            tokio::time::sleep(wait).await;
        }
    }

    /// How long until `cost` weight would be available; `None` if cost > capacity.
    pub fn wait_time(&mut self, cost: u32) -> Option<Duration> {
        if cost == 0 {
            return Some(Duration::ZERO);
        }
        if cost > self.capacity {
            return None;
        }
        let now = Instant::now();
        self.refill(now);
        let needed = u64::from(cost) * MILLI;
        let mut wait = if self.tokens_milli >= needed {
            Duration::ZERO
        } else {
            let deficit = needed - self.tokens_milli;
            let rate_milli_per_ms = u64::from(self.refill_per_minute) * MILLI / WINDOW_MS;
            let rate = rate_milli_per_ms.max(1);
            Duration::from_millis(deficit.div_ceil(rate))
        };
        if let Some(until) = self.penalized_until {
            if until > now {
                wait = wait.max(until - now);
            }
        }
        Some(wait)
    }

    /// Stop issuing tokens until `retry_after` elapses (HTTP 429 / 418).
    pub fn penalize(&mut self, retry_after: Duration) {
        let until = Instant::now() + retry_after;
        self.penalized_until = Some(match self.penalized_until {
            Some(existing) if existing > until => existing,
            _ => until,
        });
    }

    /// Whether the bucket is currently in a server-imposed penalty window.
    pub fn is_penalized(&mut self) -> bool {
        self.is_penalized_at(Instant::now())
    }

    fn is_penalized_at(&self, now: Instant) -> bool {
        self.penalized_until.is_some_and(|until| until > now)
    }

    /// Reconcile local tokens with a server-reported used-weight header.
    ///
    /// Trusts the server: remaining budget becomes `capacity - used` (floored at 0).
    pub fn sync_used_weight(&mut self, used_weight_1m: u32) {
        let remaining = self.capacity.saturating_sub(used_weight_1m);
        self.tokens_milli = u64::from(remaining) * MILLI;
        self.last_refill = Instant::now();
    }

    fn refill(&mut self, now: Instant) {
        let elapsed_ms = now.saturating_duration_since(self.last_refill).as_millis() as u64;
        if elapsed_ms == 0 {
            return;
        }
        let added_milli = u64::from(self.refill_per_minute) * MILLI * elapsed_ms / WINDOW_MS;
        let cap_milli = u64::from(self.capacity) * MILLI;
        if added_milli > 0 {
            self.tokens_milli = (self.tokens_milli + added_milli).min(cap_milli);
            self.last_refill = now;
        } else if elapsed_ms >= WINDOW_MS {
            // Very low refill rates: advance the anchor to avoid losing time.
            let consumed_ms = elapsed_ms - (elapsed_ms % WINDOW_MS);
            self.last_refill += Duration::from_millis(consumed_ms);
        }
    }
}

/// Parse an HTTP `Retry-After` header expressed in seconds to milliseconds.
#[must_use]
pub fn parse_retry_after_ms(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return seconds.checked_mul(1_000);
    }
    trimmed.parse::<f64>().ok().and_then(|seconds| {
        if seconds.is_finite() && seconds >= 0.0 {
            Some((seconds * 1_000.0).round() as u64)
        } else {
            None
        }
    })
}

/// Parse `X-MBX-USED-WEIGHT-1M` (Binance) or equivalent integer weight header.
#[must_use]
pub fn parse_used_weight(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> RateLimitConfig {
        RateLimitConfig {
            capacity: 100,
            refill_per_minute: 60, // 1 weight per second
        }
    }

    #[tokio::test(start_paused = true)]
    async fn exhausts_then_refills_over_time() {
        let mut bucket = TokenBucket::new(&config());
        assert!(bucket.try_acquire(100));
        assert!(!bucket.try_acquire(1));
        assert_eq!(bucket.available(), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(bucket.available(), 1);
        assert!(bucket.try_acquire(1));
        assert!(!bucket.try_acquire(1));
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_waits_for_required_weight() {
        let mut bucket = TokenBucket::new(&config());
        assert!(bucket.try_acquire(99));

        let start = Instant::now();
        bucket.acquire(5).await.expect("within capacity");
        // 1 token available; 4 more at 1 token/second => at least 4 seconds.
        assert!(start.elapsed() >= Duration::from_secs(4));
        assert!(bucket.available() <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cost_above_capacity_is_config_error() {
        let mut bucket = TokenBucket::new(&config());
        assert!(matches!(
            bucket.acquire(101).await,
            Err(GatewayError::Config(_))
        ));
        assert_eq!(bucket.wait_time(101), None);
    }

    #[tokio::test(start_paused = true)]
    async fn penalty_blocks_until_retry_after() {
        let mut bucket = TokenBucket::new(&config());
        bucket.penalize(Duration::from_secs(2));
        assert!(!bucket.try_acquire(1));
        assert!(bucket.is_penalized());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!bucket.is_penalized());
        assert!(bucket.try_acquire(1));
    }

    #[test]
    fn server_used_weight_reduces_budget() {
        let mut bucket = TokenBucket::new(&RateLimitConfig::binance_usdm_default());
        bucket.sync_used_weight(2_300);
        assert_eq!(bucket.available(), 100);
    }

    #[test]
    fn header_parsers() {
        assert_eq!(parse_retry_after_ms("3"), Some(3_000));
        assert_eq!(parse_retry_after_ms(" 1.5 "), Some(1_500));
        assert_eq!(parse_retry_after_ms(""), None);
        assert_eq!(parse_retry_after_ms("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after_ms("-5"), None);
        assert_eq!(parse_retry_after_ms("inf"), None);
        assert_eq!(parse_retry_after_ms("NaN"), None);
        assert_eq!(parse_used_weight("1234\n"), Some(1_234));
        assert_eq!(parse_used_weight("abc"), None);
    }
}
