//! Hive-style partition keys and query filters.
//!
//! Layout on disk (both layers): `venue=<venue>/market_type=<MT>/symbol=<BASE>-<QUOTE>/date=<YYYY-MM-DD>/hour=<HH>`.
//! `venue`, `market_type`, `symbol`, `date` and `hour` are **not** stored as
//! file columns; they are carried by the directory names so DuckDB's
//! `read_parquet(..., hive_partitioning=true)` can expose them without
//! duplicate-column conflicts.

use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, NaiveDate, Timelike, Utc};
use quant_core::{InstrumentId, TimestampNs};

use crate::error::{Result, StorageError};

/// Venue partition component for events without an instrument (global state).
pub const GLOBAL_VENUE: &str = "_global";
/// Market-type partition component for events without an instrument.
pub const GLOBAL_MARKET_TYPE: &str = "_none";
/// Symbol partition component for events without an instrument.
pub const GLOBAL_SYMBOL: &str = "_global";

/// One hour in nanoseconds.
pub const NS_PER_HOUR: i64 = 3_600_000_000_000;
/// One millisecond in nanoseconds.
pub const NS_PER_MS: i64 = 1_000_000;

/// Hive partition components for one directory level group.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PartitionKey {
    /// Venue id (lower-case) or `_global`.
    pub venue: String,
    /// `SPOT`, `LINEAR_PERPETUAL` or `_none`.
    pub market_type: String,
    /// `<BASE>-<QUOTE>` or `_global`.
    pub symbol: String,
    /// UTC date `YYYY-MM-DD` derived from the effective event timestamp.
    pub date: String,
    /// UTC hour `HH` (00-23) derived from the effective event timestamp.
    pub hour: String,
}

impl PartitionKey {
    /// Construct a partition key after validating every component against path
    /// metacharacters.
    ///
    /// # Errors
    ///
    /// [`StorageError::InvalidPartitionValue`] when a component is empty or
    /// contains `/`, `\`, `=`, NUL/control characters, or is `.` / `..`.
    pub fn new(
        venue: impl Into<String>,
        market_type: impl Into<String>,
        symbol: impl Into<String>,
        date: impl Into<String>,
        hour: impl Into<String>,
    ) -> Result<Self> {
        let key = Self {
            venue: venue.into(),
            market_type: market_type.into(),
            symbol: symbol.into(),
            date: date.into(),
            hour: hour.into(),
        };
        key.validate()?;
        Ok(key)
    }

    /// Build the partition key for an instrument (or a global event when
    /// `symbol` is `None`) at an effective UTC timestamp in nanoseconds.
    ///
    /// # Errors
    ///
    /// [`StorageError::TimestampOutOfRange`] when the timestamp cannot be
    /// converted to a UTC datetime, or [`StorageError::InvalidPartitionValue`]
    /// when an instrument component is unsafe for a path.
    pub fn for_symbol(symbol: Option<&InstrumentId>, effective_ts_ns: i64) -> Result<Self> {
        let (date, hour) = utc_date_hour(effective_ts_ns)?;
        match symbol {
            Some(instrument) => Self::new(
                instrument.venue.as_str(),
                instrument.market_type.as_str(),
                format!("{}-{}", instrument.base, instrument.quote),
                date,
                hour,
            ),
            None => Self::new(GLOBAL_VENUE, GLOBAL_MARKET_TYPE, GLOBAL_SYMBOL, date, hour),
        }
    }

    /// Validate every component for safe use as a single path segment.
    ///
    /// # Errors
    ///
    /// [`StorageError::InvalidPartitionValue`] on the first invalid component.
    pub fn validate(&self) -> Result<()> {
        validate_component("venue", &self.venue)?;
        validate_component("market_type", &self.market_type)?;
        validate_component("symbol", &self.symbol)?;
        validate_component("date", &self.date)?;
        validate_component("hour", &self.hour)?;
        Ok(())
    }

    /// Relative hive directory path: `venue=.../market_type=.../symbol=.../date=.../hour=...`.
    #[must_use]
    pub fn hive_path(&self) -> PathBuf {
        PathBuf::from(format!(
            "venue={}/market_type={}/symbol={}/date={}/hour={}",
            self.venue, self.market_type, self.symbol, self.date, self.hour
        ))
    }

    /// Start of the partition's UTC hour as epoch nanoseconds, when `date` and
    /// `hour` parse and fit `i64`.
    #[must_use]
    pub fn partition_hour_start_ns(&self) -> Option<i64> {
        let date = NaiveDate::parse_from_str(&self.date, "%Y-%m-%d").ok()?;
        let hour: u32 = self.hour.parse().ok()?;
        let naive = date.and_hms_opt(hour, 0, 0)?;
        let datetime = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
        datetime.timestamp().checked_mul(1_000_000_000)
    }

    /// Parse the five hive components out of the path of a `.parquet` file
    /// **relative to the table directory** (`venue=.../.../hour=.../part-x.parquet`).
    ///
    /// Returns `None` when the path does not follow the canonical five-level
    /// hive layout; callers decide how to treat such foreign files.
    #[must_use]
    pub fn from_relative_file_path(relative: &Path) -> Option<Self> {
        let parent = relative.parent()?;
        let mut values: [Option<String>; 5] = [None, None, None, None, None];
        let expected_keys = ["venue", "market_type", "symbol", "date", "hour"];
        let mut depth = 0_usize;
        for component in parent.components() {
            let Component::Normal(text) = component else {
                return None;
            };
            let text = text.to_str()?;
            let (key, value) = text.split_once('=')?;
            if depth >= expected_keys.len() || key != expected_keys[depth] {
                return None;
            }
            values[depth] = Some(value.to_owned());
            depth += 1;
        }
        if depth != expected_keys.len() {
            return None;
        }
        let [venue, market_type, symbol, date, hour] = values;
        let key = Self {
            venue: venue?,
            market_type: market_type?,
            symbol: symbol?,
            date: date?,
            hour: hour?,
        };
        key.validate().ok()?;
        Some(key)
    }
}

/// Convert an epoch-nanosecond timestamp to UTC `(YYYY-MM-DD, HH)`.
///
/// # Errors
///
/// [`StorageError::TimestampOutOfRange`] when the value is outside chrono's
/// representable range.
pub fn utc_date_hour(ts_ns: i64) -> Result<(String, String)> {
    let datetime = TimestampNs::from_epoch_ns(i128::from(ts_ns))
        .to_datetime()
        .map_err(|_| StorageError::TimestampOutOfRange {
            field: "effective_timestamp_ns",
            value: i128::from(ts_ns),
            target: "UTC datetime",
        })?;
    let date = datetime.format("%Y-%m-%d").to_string();
    let hour = format!("{:02}", datetime.hour());
    Ok((date, hour))
}

fn validate_component(field: &'static str, value: &str) -> Result<()> {
    let invalid = value.is_empty()
        || value == "."
        || value == ".."
        || value
            .chars()
            .any(|c| c == '/' || c == '\\' || c == '=' || c.is_control());
    if invalid {
        return Err(StorageError::InvalidPartitionValue {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

/// Filter applied by reads and row counts.
///
/// `venue`, `market_type` and `symbol` match the hive partition values
/// (`symbol` is `"<BASE>-<QUOTE>"`, global events use `_global`/`_none`/`_global`).
///
/// `start_ns`/`end_ns` are epoch nanoseconds. At row level they are compared
/// against the `timestamp_ms` column at **millisecond granularity**: a row is
/// kept when `timestamp_ms >= floor(start_ns / 1e6)` and
/// `timestamp_ms < floor(end_ns / 1e6)` (inclusive start, exclusive end).
/// Partition directories are pruned by UTC date/hour first. Tables without a
/// timestamp column (`orderbook_snapshot_levels`, `orderbook_delta_levels`)
/// are filtered by partition only. Raw-table rows are filtered by the
/// effective timestamp of the decoded envelope (same ms rule).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryFilter {
    /// Venue partition to match, e.g. `binance`.
    pub venue: Option<String>,
    /// Market-type partition to match, e.g. `LINEAR_PERPETUAL`.
    pub market_type: Option<String>,
    /// Symbol partition to match, e.g. `BTC-USDT`.
    pub symbol: Option<String>,
    /// Inclusive lower bound in epoch nanoseconds.
    pub start_ns: Option<i64>,
    /// Exclusive upper bound in epoch nanoseconds.
    pub end_ns: Option<i64>,
}

impl QueryFilter {
    /// Empty filter matching every row.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict to one venue partition.
    #[must_use]
    pub fn with_venue(mut self, venue: impl Into<String>) -> Self {
        self.venue = Some(venue.into());
        self
    }

    /// Restrict to one market-type partition.
    #[must_use]
    pub fn with_market_type(mut self, market_type: impl Into<String>) -> Self {
        self.market_type = Some(market_type.into());
        self
    }

    /// Restrict to one symbol partition (`<BASE>-<QUOTE>` or `_global`).
    #[must_use]
    pub fn with_symbol(mut self, symbol: impl Into<String>) -> Self {
        self.symbol = Some(symbol.into());
        self
    }

    /// Set the inclusive lower bound in epoch nanoseconds.
    #[must_use]
    pub fn with_start_ns(mut self, start_ns: i64) -> Self {
        self.start_ns = Some(start_ns);
        self
    }

    /// Set the exclusive upper bound in epoch nanoseconds.
    #[must_use]
    pub fn with_end_ns(mut self, end_ns: i64) -> Self {
        self.end_ns = Some(end_ns);
        self
    }

    /// Set both bounds of a half-open `[start_ns, end_ns)` window.
    #[must_use]
    pub fn with_time_range_ns(mut self, start_ns: i64, end_ns: i64) -> Self {
        self.start_ns = Some(start_ns);
        self.end_ns = Some(end_ns);
        self
    }

    /// Whether no predicate is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.venue.is_none()
            && self.market_type.is_none()
            && self.symbol.is_none()
            && self.start_ns.is_none()
            && self.end_ns.is_none()
    }

    /// Validate that `start_ns <= end_ns` when both are present.
    ///
    /// # Errors
    ///
    /// [`StorageError::InvalidQuery`] when `start_ns > end_ns`.
    pub fn validate(&self) -> Result<()> {
        if let (Some(start), Some(end)) = (self.start_ns, self.end_ns) {
            if start > end {
                return Err(StorageError::InvalidQuery(format!(
                    "start_ns ({start}) must not exceed end_ns ({end})"
                )));
            }
        }
        Ok(())
    }

    /// Inclusive lower bound converted to epoch milliseconds (floor).
    #[must_use]
    pub fn start_ms(&self) -> Option<i64> {
        self.start_ns.map(|ns| ns.div_euclid(NS_PER_MS))
    }

    /// Exclusive upper bound converted to epoch milliseconds (floor).
    #[must_use]
    pub fn end_ms(&self) -> Option<i64> {
        self.end_ns.map(|ns| ns.div_euclid(NS_PER_MS))
    }

    /// Whether a row with `timestamp_ms` passes the half-open time window.
    #[must_use]
    pub fn matches_timestamp_ms(&self, timestamp_ms: i64) -> bool {
        if let Some(start_ms) = self.start_ms() {
            if timestamp_ms < start_ms {
                return false;
            }
        }
        if let Some(end_ms) = self.end_ms() {
            if timestamp_ms >= end_ms {
                return false;
            }
        }
        true
    }

    /// Partition pruning: whether a hive partition can contain matching rows.
    ///
    /// Venue/market-type/symbol must match exactly when set. For time bounds
    /// the partition hour `[hour_start, hour_start + 1h)` is intersected with
    /// `[start_ns, end_ns)`: a partition is skipped when `end_ns <= hour_start`
    /// or `start_ns >= hour_end`. Partitions whose date/hour cannot be parsed
    /// are not pruned (row-level filtering still applies).
    #[must_use]
    pub fn matches_partition(&self, partition: &PartitionKey) -> bool {
        if let Some(venue) = &self.venue {
            if venue != &partition.venue {
                return false;
            }
        }
        if let Some(market_type) = &self.market_type {
            if market_type != &partition.market_type {
                return false;
            }
        }
        if let Some(symbol) = &self.symbol {
            if symbol != &partition.symbol {
                return false;
            }
        }
        if self.start_ns.is_some() || self.end_ns.is_some() {
            if let Some(hour_start) = partition.partition_hour_start_ns() {
                if let Some(hour_end) = hour_start.checked_add(NS_PER_HOUR) {
                    if let Some(end_ns) = self.end_ns {
                        if end_ns <= hour_start {
                            return false;
                        }
                    }
                    if let Some(start_ns) = self.start_ns {
                        if start_ns >= hour_end {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::{MarketType, VenueId};

    fn instrument() -> InstrumentId {
        InstrumentId::new(
            VenueId::new("binance").expect("venue"),
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            "BTCUSDT",
        )
        .expect("instrument")
    }

    #[test]
    fn date_hour_for_known_timestamp() {
        // 1_700_000_000_000 ms = 2023-11-14T22:13:20Z
        let ns = 1_700_000_000_000_i64 * NS_PER_MS;
        assert_eq!(
            utc_date_hour(ns).expect("valid"),
            ("2023-11-14".to_owned(), "22".to_owned())
        );
    }

    #[test]
    fn date_hour_rolls_over_at_midnight_utc() {
        // 2024-01-01T00:00:00Z
        let ns = 1_704_067_200_i64 * 1_000_000_000;
        assert_eq!(
            utc_date_hour(ns).expect("valid"),
            ("2024-01-01".to_owned(), "00".to_owned())
        );
        assert_eq!(
            utc_date_hour(ns - 1).expect("valid"),
            ("2023-12-31".to_owned(), "23".to_owned())
        );
    }

    #[test]
    fn partition_key_for_instrument_and_global() {
        let ns = 1_700_000_000_000 * NS_PER_MS;
        let key = PartitionKey::for_symbol(Some(&instrument()), ns).expect("key");
        assert_eq!(key.venue, "binance");
        assert_eq!(key.market_type, "LINEAR_PERPETUAL");
        assert_eq!(key.symbol, "BTC-USDT");
        assert_eq!(key.date, "2023-11-14");
        assert_eq!(key.hour, "22");
        assert_eq!(
            key.hive_path().to_string_lossy(),
            "venue=binance/market_type=LINEAR_PERPETUAL/symbol=BTC-USDT/date=2023-11-14/hour=22"
        );

        let global = PartitionKey::for_symbol(None, ns).expect("key");
        assert_eq!(
            global.hive_path().to_string_lossy(),
            "venue=_global/market_type=_none/symbol=_global/date=2023-11-14/hour=22"
        );
    }

    #[test]
    fn partition_key_rejects_path_metacharacters() {
        assert!(PartitionKey::new("binance", "SPOT", "BTC/USDT", "2023-11-14", "22").is_err());
        assert!(PartitionKey::new("", "SPOT", "BTC-USDT", "2023-11-14", "22").is_err());
        assert!(PartitionKey::new("..", "SPOT", "BTC-USDT", "2023-11-14", "22").is_err());
        assert!(PartitionKey::new("binance", "SPOT", "BTC=USDT", "2023-11-14", "22").is_err());
        assert!(PartitionKey::new("binance", "SPOT", "BTC\\USDT", "2023-11-14", "22").is_err());
    }

    #[test]
    fn hive_path_roundtrips() {
        let key =
            PartitionKey::new("binance", "SPOT", "BTC-USDT", "2023-11-14", "22").expect("key");
        let relative = key.hive_path().join("part-123.parquet");
        assert_eq!(
            PartitionKey::from_relative_file_path(&relative),
            Some(key.clone())
        );
        assert_eq!(
            PartitionKey::from_relative_file_path(Path::new("part-1.parquet")),
            None
        );
        assert_eq!(
            PartitionKey::from_relative_file_path(Path::new(
                "venue=binance/symbol=BTC-USDT/date=2023-11-14/hour=22/part-1.parquet"
            )),
            None
        );
    }

    #[test]
    fn partition_hour_bounds_are_utc_hour() {
        let key =
            PartitionKey::new("binance", "SPOT", "BTC-USDT", "2023-11-14", "22").expect("key");
        let start = key.partition_hour_start_ns().expect("parsable");
        // 2023-11-14T22:00:00Z
        assert_eq!(start, 1_699_999_200_i64 * 1_000_000_000);
    }

    #[test]
    fn filter_matches_partitions_and_timestamps() {
        let ns = 1_700_000_000_000 * NS_PER_MS;
        let key = PartitionKey::for_symbol(Some(&instrument()), ns).expect("key");
        let base = QueryFilter::new();
        assert!(base.matches_partition(&key));

        let by_venue = QueryFilter::new().with_venue("binance");
        assert!(by_venue.matches_partition(&key));
        assert!(!QueryFilter::new()
            .with_venue("bybit")
            .matches_partition(&key));
        assert!(!QueryFilter::new()
            .with_market_type("SPOT")
            .matches_partition(&key));
        assert!(QueryFilter::new()
            .with_symbol("BTC-USDT")
            .matches_partition(&key));
        assert!(!QueryFilter::new()
            .with_symbol("BTCUSDT")
            .matches_partition(&key));

        // Window ending exactly at the partition start is pruned.
        let hour_start = key.partition_hour_start_ns().expect("parsable");
        assert!(hour_start <= ns && ns < hour_start + NS_PER_HOUR);
        assert!(!QueryFilter::new()
            .with_time_range_ns(0, hour_start)
            .matches_partition(&key));
        // Window starting exactly at the partition end is pruned.
        assert!(!QueryFilter::new()
            .with_time_range_ns(hour_start + NS_PER_HOUR, hour_start + NS_PER_HOUR + 1)
            .matches_partition(&key));
        // Overlapping windows are kept.
        assert!(QueryFilter::new()
            .with_time_range_ns(hour_start - 1, hour_start + 1)
            .matches_partition(&key));
        assert!(QueryFilter::new()
            .with_time_range_ns(hour_start + NS_PER_HOUR - 1, hour_start + NS_PER_HOUR)
            .matches_partition(&key));

        // `ns` is ms-aligned; `ns + 1.5 ms` floors to the next millisecond
        // boundary, so only `timestamp_ms == ns / 1e6` falls inside.
        let filter = QueryFilter::new().with_time_range_ns(ns, ns + 1_500_000);
        assert_eq!(filter.start_ms(), Some(1_700_000_000_000));
        assert_eq!(filter.end_ms(), Some(1_700_000_000_001));
        assert!(filter.matches_timestamp_ms(1_700_000_000_000));
        assert!(!filter.matches_timestamp_ms(1_700_000_000_001));
        assert!(!filter.matches_timestamp_ms(1_699_999_999_999));
    }

    #[test]
    fn filter_validation_rejects_inverted_window() {
        let filter = QueryFilter::new().with_time_range_ns(10, 5);
        assert!(matches!(
            filter.validate(),
            Err(StorageError::InvalidQuery(_))
        ));
        assert!(QueryFilter::new()
            .with_time_range_ns(5, 5)
            .validate()
            .is_ok());
        assert!(QueryFilter::new().is_empty());
        assert!(!QueryFilter::new().with_venue("x").is_empty());
    }
}
