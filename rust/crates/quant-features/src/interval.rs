//! Supported feature aggregation periods (100ms to 15 minutes).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{FeatureError, Result};

/// Fixed-duration feature bar interval.
///
/// Bars are left-closed and right-open `[open_ns, close_ns)` in exchange time;
/// `open_ns` is aligned to `floor(ts_ns / duration_ns) * duration_ns` in UTC
/// epoch nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FeatureInterval {
    /// 100 milliseconds.
    #[serde(rename = "100ms")]
    Ms100,
    /// 250 milliseconds.
    #[serde(rename = "250ms")]
    Ms250,
    /// 500 milliseconds.
    #[serde(rename = "500ms")]
    Ms500,
    /// 1 second.
    #[serde(rename = "1s")]
    S1,
    /// 5 seconds.
    #[serde(rename = "5s")]
    S5,
    /// 15 seconds.
    #[serde(rename = "15s")]
    S15,
    /// 1 minute.
    #[serde(rename = "1m")]
    M1,
    /// 5 minutes.
    #[serde(rename = "5m")]
    M5,
    /// 15 minutes.
    #[serde(rename = "15m")]
    M15,
}

impl FeatureInterval {
    /// Every supported interval, shortest first.
    pub const ALL: [Self; 9] = [
        Self::Ms100,
        Self::Ms250,
        Self::Ms500,
        Self::S1,
        Self::S5,
        Self::S15,
        Self::M1,
        Self::M5,
        Self::M15,
    ];

    /// Canonical string label (`"100ms"`, `"1s"`, `"15m"`, ...).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ms100 => "100ms",
            Self::Ms250 => "250ms",
            Self::Ms500 => "500ms",
            Self::S1 => "1s",
            Self::S5 => "5s",
            Self::S15 => "15s",
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
        }
    }

    /// Interval duration in nanoseconds.
    #[must_use]
    pub const fn duration_ns(self) -> i128 {
        match self {
            Self::Ms100 => 100_000_000,
            Self::Ms250 => 250_000_000,
            Self::Ms500 => 500_000_000,
            Self::S1 => 1_000_000_000,
            Self::S5 => 5_000_000_000,
            Self::S15 => 15_000_000_000,
            Self::M1 => 60_000_000_000,
            Self::M5 => 300_000_000_000,
            Self::M15 => 900_000_000_000,
        }
    }

    /// Interval duration in milliseconds.
    #[must_use]
    pub const fn duration_ms(self) -> i64 {
        (self.duration_ns() / 1_000_000) as i64
    }

    /// Floor `ts_ns` to the start of its bar bucket.
    #[must_use]
    pub const fn bucket_open_ns(self, ts_ns: i128) -> i128 {
        ts_ns - ts_ns.rem_euclid(self.duration_ns())
    }

    /// Exclusive end timestamp of the bar bucket containing `ts_ns`.
    #[must_use]
    pub const fn bucket_close_ns(self, ts_ns: i128) -> i128 {
        self.bucket_open_ns(ts_ns) + self.duration_ns()
    }
}

impl fmt::Display for FeatureInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FeatureInterval {
    type Err = FeatureError;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "100ms" => Ok(Self::Ms100),
            "250ms" => Ok(Self::Ms250),
            "500ms" => Ok(Self::Ms500),
            "1s" | "1sec" | "1000ms" => Ok(Self::S1),
            "5s" => Ok(Self::S5),
            "15s" => Ok(Self::S15),
            "1m" => Ok(Self::M1),
            "5m" => Ok(Self::M5),
            "15m" => Ok(Self::M15),
            other => Err(FeatureError::InvalidInterval(other.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_cover_100ms_to_15m() {
        assert_eq!(FeatureInterval::ALL.len(), 9);
        assert_eq!(FeatureInterval::Ms100.duration_ns(), 100_000_000);
        assert_eq!(FeatureInterval::M15.duration_ns(), 900_000_000_000);
        assert_eq!(FeatureInterval::S1.duration_ms(), 1_000);
        assert_eq!(FeatureInterval::M15.duration_ms(), 900_000);
    }

    #[test]
    fn from_str_roundtrips_and_rejects_unknown() {
        for interval in FeatureInterval::ALL {
            let parsed: FeatureInterval = interval.as_str().parse().expect("valid interval");
            assert_eq!(parsed, interval);
        }
        assert_eq!(
            "1000ms".parse::<FeatureInterval>().expect("alias"),
            FeatureInterval::S1
        );
        let err = "2h".parse::<FeatureInterval>().expect_err("unsupported");
        assert!(matches!(err, FeatureError::InvalidInterval(_)));
    }

    #[test]
    fn buckets_align_on_utc_epoch_and_are_half_open() {
        // 2023-11-14T22:15:00Z is aligned to 15m, 1m, 1s, 100ms.
        let base_ns: i128 = 1_700_000_100_000_000_000;
        for interval in FeatureInterval::ALL {
            assert_eq!(interval.bucket_open_ns(base_ns), base_ns);
            assert!(interval.bucket_open_ns(base_ns + interval.duration_ns() - 1) == base_ns);
            assert_eq!(
                interval.bucket_open_ns(base_ns + interval.duration_ns()),
                base_ns + interval.duration_ns()
            );
            assert_eq!(
                interval.bucket_close_ns(base_ns),
                base_ns + interval.duration_ns()
            );
        }
    }
}
