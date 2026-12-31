//! Deterministic exponential backoff with integer jitter.
//!
//! No floating point is used: delays are computed in whole milliseconds so the
//! schedule is reproducible across platforms and easily unit-tested.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::ReconnectConfig;

/// Exponential reconnect backoff iterator.
#[derive(Clone, Debug)]
pub struct ExponentialBackoff {
    config: ReconnectConfig,
    attempt: u32,
    rng_state: u64,
}

impl ExponentialBackoff {
    /// Create a backoff from configuration with a time-derived jitter seed.
    #[must_use]
    pub fn new(config: ReconnectConfig) -> Self {
        Self::with_seed(config, default_seed())
    }

    /// Create a backoff with an explicit seed for reproducible tests.
    #[must_use]
    pub fn with_seed(config: ReconnectConfig, seed: u64) -> Self {
        Self {
            config,
            attempt: 0,
            rng_state: seed | 1,
        }
    }

    /// Number of delays produced so far (i.e. consecutive failures).
    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Reset the attempt counter after a successful connection.
    pub const fn reset(&mut self) {
        self.attempt = 0;
    }

    /// Return the next delay, or `None` once `max_attempts` is exhausted.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if let Some(max) = self.config.max_attempts {
            if self.attempt >= max {
                return None;
            }
        }
        let base_ms = self.base_delay_ms(self.attempt);
        let jittered_ms = self.apply_jitter(base_ms);
        self.attempt = self.attempt.saturating_add(1);
        Some(Duration::from_millis(
            jittered_ms.clamp(1, self.config.max_delay_ms),
        ))
    }

    /// Base delay for a zero-based attempt index: `initial * multiplier^n` capped.
    fn base_delay_ms(&self, attempt: u32) -> u64 {
        let mut delay = self.config.initial_delay_ms;
        for _ in 0..attempt {
            if self.config.multiplier <= 1 {
                break;
            }
            let next = delay.saturating_mul(u64::from(self.config.multiplier));
            if next >= self.config.max_delay_ms {
                return self.config.max_delay_ms;
            }
            delay = next;
        }
        delay.min(self.config.max_delay_ms)
    }

    /// Apply symmetric integer jitter within `jitter_bps` basis points.
    fn apply_jitter(&mut self, base_ms: u64) -> u64 {
        let bps = u64::from(self.config.jitter_bps);
        if bps == 0 {
            return base_ms;
        }
        let span = base_ms.saturating_mul(bps) / 10_000;
        if span == 0 {
            return base_ms;
        }
        let width = span.saturating_mul(2).saturating_add(1);
        let offset = (self.next_random() % width).min(span);
        if self.next_random() % 2 == 0 {
            base_ms.saturating_sub(offset)
        } else {
            base_ms.saturating_add(offset)
        }
    }

    fn next_random(&mut self) -> u64 {
        // SplitMix64: tiny, deterministic, adequate for jitter.
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn default_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x5EED_5EED_5EED_5EED, |elapsed| {
            elapsed.as_nanos() as u64 ^ 0x9E37_79B9_7F4A_7C15
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ReconnectConfig {
        ReconnectConfig {
            initial_delay_ms: 100,
            max_delay_ms: 1_000,
            multiplier: 2,
            jitter_bps: 0,
            max_attempts: None,
        }
    }

    #[test]
    fn doubles_until_cap_without_jitter() {
        let mut backoff = ExponentialBackoff::with_seed(config(), 42);
        let delays: Vec<u64> = (0..6)
            .map(|_| {
                backoff
                    .next_delay()
                    .expect("unlimited")
                    .as_millis()
                    .try_into()
                    .expect("fits u64")
            })
            .collect();
        assert_eq!(delays, vec![100, 200, 400, 800, 1_000, 1_000]);
        assert_eq!(backoff.attempt(), 6);
    }

    #[test]
    fn jitter_stays_within_configured_band() {
        let mut cfg = config();
        cfg.jitter_bps = 2_000; // +/-20%
        let mut backoff = ExponentialBackoff::with_seed(cfg, 7);
        let bases_ms = [100_u64, 200, 400, 800, 1_000, 1_000];
        for base in bases_ms {
            let delay = backoff
                .next_delay()
                .expect("unlimited")
                .as_millis()
                .try_into()
                .expect("fits u64");
            let low = base * 80 / 100;
            let high = (base * 120 / 100).min(1_000);
            assert!(
                (low..=high).contains(&delay),
                "delay {delay} outside [{low}, {high}] for base {base}"
            );
        }
    }

    #[test]
    fn respects_max_attempts_and_reset() {
        let mut cfg = config();
        cfg.max_attempts = Some(2);
        let mut backoff = ExponentialBackoff::with_seed(cfg, 1);
        assert!(backoff.next_delay().is_some());
        assert!(backoff.next_delay().is_some());
        assert!(backoff.next_delay().is_none());
        backoff.reset();
        assert_eq!(backoff.attempt(), 0);
        assert!(backoff.next_delay().is_some());
    }
}
