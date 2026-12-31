//! Multi-basis UTC nanosecond timestamps.
//!
//! The legacy Python model (`core.timestamp.Timestamp`) stores `epoch_ms`.
//! Milliseconds can be *losslessly widened* to nanoseconds (x 1_000_000), but
//! sub-millisecond nanoseconds cannot be narrowed back without losing
//! precision. [`TimestampNs::epoch_ms`] therefore returns a typed error on
//! sub-ms values instead of silently truncating.
//!
//! Four distinct time bases are kept separate:
//! - `exchange_ts_ns`: venue-provided event time (may be absent or ms-resolution).
//! - `receive_ts_ns`: local UTC time when the event was received.
//! - `processing_ts_ns`: local UTC time when processing started.
//! - `monotonic_ns`: process-relative monotonic clock for latency measurement.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{QuantError, Result};

/// Nanoseconds per millisecond.
pub const NS_PER_MS: i128 = 1_000_000;
const NS_PER_SECOND: i128 = 1_000_000_000;

/// UTC epoch nanoseconds, explicitly distinct from epoch milliseconds.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct TimestampNs(pub i128);

impl TimestampNs {
    /// Construct from UTC epoch nanoseconds.
    #[must_use]
    pub const fn from_epoch_ns(epoch_ns: i128) -> Self {
        Self(epoch_ns)
    }

    /// Losslessly widen a legacy Python epoch-ms value to nanoseconds.
    pub fn from_epoch_ms(epoch_ms: i64) -> Result<Self> {
        let ns = i128::from(epoch_ms)
            .checked_mul(NS_PER_MS)
            .ok_or_else(|| QuantError::InvalidTimestamp("epoch_ms overflow in ns".into()))?;
        Ok(Self(ns))
    }

    /// Return the UTC epoch nanosecond value.
    #[must_use]
    pub const fn epoch_ns(self) -> i128 {
        self.0
    }

    /// Narrow to epoch milliseconds **only** when the value is an exact ms multiple.
    pub fn epoch_ms(self) -> Result<i64> {
        if self.0 % NS_PER_MS != 0 {
            return Err(QuantError::SubMillisecondPrecision(self.0));
        }
        i64::try_from(self.0 / NS_PER_MS)
            .map_err(|_| QuantError::InvalidTimestamp("epoch_ms out of i64 range".into()))
    }

    /// Current UTC time in epoch nanoseconds.
    pub fn now_utc() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| QuantError::InvalidTimestamp(err.to_string()))?
            .as_nanos();
        let ns = i128::try_from(nanos)
            .map_err(|_| QuantError::InvalidTimestamp("system clock out of i128 range".into()))?;
        Ok(Self(ns))
    }

    /// Convert to a timezone-aware UTC `chrono` datetime.
    pub fn to_datetime(self) -> Result<DateTime<Utc>> {
        let secs = i64::try_from(self.0.div_euclid(NS_PER_SECOND))
            .map_err(|_| QuantError::InvalidTimestamp("seconds out of range".into()))?;
        let subsec_nanos = self.0.rem_euclid(NS_PER_SECOND) as u32;
        DateTime::from_timestamp(secs, subsec_nanos)
            .ok_or_else(|| QuantError::InvalidTimestamp("datetime out of chrono range".into()))
    }

    /// Parse an RFC 3339 timestamp with up to nanosecond precision.
    pub fn from_rfc3339(value: &str) -> Result<Self> {
        let dt = DateTime::parse_from_rfc3339(value)
            .map_err(|err| QuantError::InvalidTimestamp(format!("{value:?}: {err}")))?;
        let nanos = dt.timestamp_nanos_opt().ok_or_else(|| {
            QuantError::InvalidTimestamp("timestamp out of nanosecond range".into())
        })?;
        Ok(Self(i128::from(nanos)))
    }

    /// Format as an RFC 3339 UTC string with nanosecond precision.
    pub fn to_rfc3339(self) -> Result<String> {
        Ok(self
            .to_datetime()?
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
    }
}

/// Process-relative monotonic clock in nanoseconds (never mixed with epoch time).
pub fn monotonic_now_ns() -> u128 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_nanos()
}

/// The four time bases attached to every market event crossing the Rust core.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventTimestamps {
    pub exchange_ts_ns: Option<TimestampNs>,
    pub receive_ts_ns: TimestampNs,
    pub processing_ts_ns: TimestampNs,
    pub monotonic_ns: u128,
}

impl EventTimestamps {
    /// Construct explicitly from all four time bases.
    #[must_use]
    pub const fn new(
        exchange_ts_ns: Option<TimestampNs>,
        receive_ts_ns: TimestampNs,
        processing_ts_ns: TimestampNs,
        monotonic_ns: u128,
    ) -> Self {
        Self {
            exchange_ts_ns,
            receive_ts_ns,
            processing_ts_ns,
            monotonic_ns,
        }
    }

    /// Capture local receive/processing/monotonic time for an exchange timestamp in ms.
    pub fn from_exchange_ms(exchange_ms: i64) -> Result<Self> {
        let exchange_ts_ns = TimestampNs::from_epoch_ms(exchange_ms)?;
        let receive_ts_ns = TimestampNs::now_utc()?;
        Ok(Self {
            exchange_ts_ns: Some(exchange_ts_ns),
            receive_ts_ns,
            processing_ts_ns: receive_ts_ns,
            monotonic_ns: monotonic_now_ns(),
        })
    }

    /// Capture all local clocks for an event without an exchange timestamp.
    pub fn capture_without_exchange_ts() -> Result<Self> {
        let receive_ts_ns = TimestampNs::now_utc()?;
        Ok(Self {
            exchange_ts_ns: None,
            receive_ts_ns,
            processing_ts_ns: receive_ts_ns,
            monotonic_ns: monotonic_now_ns(),
        })
    }

    /// Validate that local timestamps are positive and strictly separated in time bases.
    pub fn validate(&self) -> Result<()> {
        if self.receive_ts_ns.epoch_ns() <= 0 || self.processing_ts_ns.epoch_ns() <= 0 {
            return Err(QuantError::InvalidTimestamp(
                "receive/processing timestamps must be positive".into(),
            ));
        }
        if let Some(exchange) = self.exchange_ts_ns {
            if exchange.epoch_ns() <= 0 {
                return Err(QuantError::InvalidTimestamp(
                    "exchange timestamp must be positive".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ms_to_ns_is_exact_and_back() {
        let ts = TimestampNs::from_epoch_ms(1_700_000_000_000).expect("valid ms");
        assert_eq!(ts.epoch_ns(), 1_700_000_000_000_000_000);
        assert_eq!(ts.epoch_ms().expect("exact ms"), 1_700_000_000_000);
    }

    #[test]
    fn sub_ms_never_silently_truncates_to_epoch_ms() {
        let ts = TimestampNs::from_epoch_ns(1_700_000_000_000_123_456);
        assert_eq!(
            ts.epoch_ms(),
            Err(QuantError::SubMillisecondPrecision(
                1_700_000_000_000_123_456
            ))
        );
    }

    #[test]
    fn rfc3339_roundtrip_with_nanoseconds() {
        let ts = TimestampNs::from_epoch_ns(1_700_000_000_000_123_456);
        let text = ts.to_rfc3339().expect("format");
        assert_eq!(text, "2023-11-14T22:13:20.000123456Z");
        assert_eq!(TimestampNs::from_rfc3339(&text).expect("parse"), ts);
    }

    #[test]
    fn event_timestamps_keep_bases_distinct_and_valid() {
        let stamps = EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("capture");
        stamps.validate().expect("valid");
        assert_eq!(
            stamps
                .exchange_ts_ns
                .expect("present")
                .epoch_ms()
                .expect("ms"),
            1_700_000_000_000
        );
        assert_ne!(stamps.monotonic_ns, 0);
    }
}
