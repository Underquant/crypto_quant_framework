//! Storage configuration types.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use parquet::basic::ZstdLevel;

use crate::error::{Result, StorageError};

/// Compression codec used for newly written Parquet files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Compression {
    /// Snappy block compression (default: fast, moderate ratio).
    #[default]
    Snappy,
    /// Zstandard block compression (slower, better ratio).
    Zstd,
    /// No compression.
    Uncompressed,
}

impl Compression {
    /// Lower-case configuration name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snappy => "snappy",
            Self::Zstd => "zstd",
            Self::Uncompressed => "uncompressed",
        }
    }

    /// Map to the Parquet writer codec.
    #[must_use]
    pub fn parquet_compression(self) -> parquet::basic::Compression {
        match self {
            Self::Snappy => parquet::basic::Compression::SNAPPY,
            Self::Zstd => parquet::basic::Compression::ZSTD(ZstdLevel::default()),
            Self::Uncompressed => parquet::basic::Compression::UNCOMPRESSED,
        }
    }
}

impl fmt::Display for Compression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Compression {
    type Err = StorageError;

    /// Parse `snappy`, `zstd` or `uncompressed` (ASCII case-insensitive).
    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "snappy" => Ok(Self::Snappy),
            "zstd" => Ok(Self::Zstd),
            "uncompressed" | "none" => Ok(Self::Uncompressed),
            other => Err(StorageError::InvalidConfig(format!(
                "unknown compression {other:?}; expected one of snappy, zstd, uncompressed"
            ))),
        }
    }
}

impl From<Compression> for parquet::basic::Compression {
    fn from(value: Compression) -> Self {
        value.parquet_compression()
    }
}

/// Configuration for a [`crate::ParquetStore`].
///
/// Defaults: Snappy compression, dedup enabled, raw layer enabled, and
/// `max_buffered_events = 1024`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageConfig {
    /// Root directory owning `raw/` and `standardized/` layers.
    pub root: PathBuf,
    /// Compression codec for new Parquet files.
    pub compression: Compression,
    /// Skip events whose deterministic `event_id` was already stored.
    pub dedup: bool,
    /// Persist the lossless raw layer (`<root>/raw/...`).
    pub raw_enabled: bool,
    /// Flush automatically once this many events are buffered.
    pub max_buffered_events: usize,
}

impl StorageConfig {
    /// Default configuration rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            compression: Compression::Snappy,
            dedup: true,
            raw_enabled: true,
            max_buffered_events: 1024,
        }
    }

    /// Set the Parquet compression codec.
    #[must_use]
    pub fn with_compression(mut self, compression: Compression) -> Self {
        self.compression = compression;
        self
    }

    /// Enable or disable dedup by deterministic `event_id`.
    #[must_use]
    pub fn with_dedup(mut self, dedup: bool) -> Self {
        self.dedup = dedup;
        self
    }

    /// Enable or disable the raw layer.
    #[must_use]
    pub fn with_raw_enabled(mut self, raw_enabled: bool) -> Self {
        self.raw_enabled = raw_enabled;
        self
    }

    /// Set the auto-flush threshold in events.
    #[must_use]
    pub fn with_max_buffered_events(mut self, max_buffered_events: usize) -> Self {
        self.max_buffered_events = max_buffered_events;
        self
    }

    /// Reject an empty root path or a zero buffer threshold.
    pub fn validate(&self) -> Result<()> {
        if self.root.as_os_str().is_empty() {
            return Err(StorageError::InvalidConfig(
                "storage root must not be empty".to_owned(),
            ));
        }
        if self.max_buffered_events == 0 {
            return Err(StorageError::InvalidConfig(
                "max_buffered_events must be greater than 0".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compression_roundtrips_through_strings() {
        for compression in [
            Compression::Snappy,
            Compression::Zstd,
            Compression::Uncompressed,
        ] {
            let text = compression.to_string();
            assert_eq!(
                Compression::from_str(&text).expect("parse"),
                compression,
                "roundtrip {text}"
            );
        }
        assert_eq!(
            Compression::from_str("ZSTD").expect("case insensitive"),
            Compression::Zstd
        );
        assert!(Compression::from_str("lz4").is_err());
    }

    #[test]
    fn config_builder_and_validation() {
        let config = StorageConfig::new("/tmp/x")
            .with_compression(Compression::Zstd)
            .with_dedup(false)
            .with_raw_enabled(false)
            .with_max_buffered_events(8);
        assert_eq!(config.compression, Compression::Zstd);
        assert!(!config.dedup);
        assert!(!config.raw_enabled);
        assert_eq!(config.max_buffered_events, 8);
        config.validate().expect("valid");

        let empty = StorageConfig::new("");
        assert!(matches!(
            empty.validate(),
            Err(StorageError::InvalidConfig(_))
        ));
        let zero_buffer = StorageConfig::new("/tmp/x").with_max_buffered_events(0);
        assert!(matches!(
            zero_buffer.validate(),
            Err(StorageError::InvalidConfig(_))
        ));
    }

    #[test]
    fn defaults_match_documented_values() {
        let config = StorageConfig::new("/tmp/defaults");
        assert_eq!(config.compression, Compression::Snappy);
        assert!(config.dedup);
        assert!(config.raw_enabled);
        assert_eq!(config.max_buffered_events, 1024);
    }
}
