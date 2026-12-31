//! Typed errors for the feature engine.

use thiserror::Error;

use quant_core::QuantError;

/// Errors returned by the feature engine and batch helpers.
#[derive(Debug, Error)]
pub enum FeatureError {
    /// The [`crate::FeatureConfig`] violates a structural invariant.
    #[error("invalid feature config: {0}")]
    InvalidConfig(String),
    /// A feature interval string is not one of the supported periods.
    #[error("invalid feature interval: {0:?} (expected one of 100ms, 250ms, 500ms, 1s, 5s, 15s, 1m, 5m, 15m)")]
    InvalidInterval(String),
    /// Events must arrive in non-decreasing effective exchange time.
    #[error(
        "out-of-order event timestamp for {symbol}: received {received_ns} ns after {last_ns} ns"
    )]
    OutOfOrderTimestamp {
        /// Symbol of the offending event (`<global>` when the payload has no symbol).
        symbol: String,
        /// Last accepted effective timestamp in nanoseconds.
        last_ns: i128,
        /// Effective timestamp of the rejected event in nanoseconds.
        received_ns: i128,
    },
    /// Exact-decimal arithmetic overflow or domain error.
    #[error("feature arithmetic error: {0}")]
    Arithmetic(String),
    /// Invalid JSON envelope input.
    #[error("invalid envelope json: {0}")]
    Json(#[from] serde_json::Error),
    /// The event envelope or payload failed validation.
    #[error(transparent)]
    Event(#[from] QuantError),
}

/// Convenience result alias for the crate.
pub type Result<T> = std::result::Result<T, FeatureError>;
