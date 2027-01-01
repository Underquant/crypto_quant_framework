//! Error types for `quant-backtest`.

use thiserror::Error;

use quant_core::QuantError;

/// Result alias for the backtest crate.
pub type Result<T> = std::result::Result<T, BacktestError>;

/// Errors returned by the backtest engine and its configuration/scenario helpers.
///
/// Rejections of strategy-submitted orders are **not** errors: they are recorded as
/// [`crate::OrderReport`] entries with a [`crate::RejectReason`]. Errors here mean the
/// engine could not meaningfully continue (invalid configuration, malformed input,
/// non-monotonic event time, missing contract specification, or arithmetic overflow).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BacktestError {
    /// Invalid configuration or contract registration.
    #[error("invalid backtest config: {0}")]
    InvalidConfig(String),
    /// Events must arrive in non-decreasing canonical time.
    #[error(
        "out-of-order event timestamp for {symbol}: canonical {received_ns} ns arrived after {last_ns} ns"
    )]
    OutOfOrderTimestamp {
        /// Symbol of the offending event (`<global>` when the payload has no symbol).
        symbol: String,
        /// Last accepted canonical timestamp (nanoseconds).
        last_ns: i128,
        /// Canonical timestamp of the rejected event (nanoseconds).
        received_ns: i128,
    },
    /// An event referenced a symbol without a registered [`quant_core::ContractSpec`].
    #[error("no contract spec registered for symbol {symbol}")]
    MissingContract {
        /// Canonical symbol string.
        symbol: String,
    },
    /// Checked decimal arithmetic failed (overflow / division by zero).
    #[error("backtest arithmetic error: {0}")]
    Arithmetic(String),
    /// Domain event/envelope validation failed.
    #[error(transparent)]
    Event(#[from] QuantError),
    /// JSON parsing/serialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A scenario or scripted strategy input was malformed.
    #[error("invalid backtest scenario: {0}")]
    InvalidScenario(String),
    /// `--expect-hash` did not match the recomputed replay hash.
    #[error("replay hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Hash requested by the caller.
        expected: String,
        /// Deterministic hash computed from the result.
        actual: String,
    },
    /// Reading a recorded event stream from a `quant-storage` Parquet store failed.
    #[cfg(feature = "storage")]
    #[error(transparent)]
    Storage(#[from] quant_storage::StorageError),
}
