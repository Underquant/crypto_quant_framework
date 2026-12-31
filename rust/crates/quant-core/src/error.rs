//! Unified error type for the Rust quant core.
//!
//! Every invariant violation is surfaced as a typed [`QuantError`] instead of a
//! panic, so the PyO3 boundary can map each variant to a Python exception.

use thiserror::Error;

/// Result alias used throughout the Rust workspace.
pub type Result<T> = std::result::Result<T, QuantError>;

/// Errors raised by core models, events, order books, and bindings.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum QuantError {
    #[error("invalid symbol: {0}")]
    InvalidSymbol(String),

    #[error("invalid venue id: {0}")]
    InvalidVenue(String),

    #[error("invalid decimal value: {0}")]
    InvalidDecimal(String),

    #[error("invalid precision rule: {0}")]
    InvalidPrecision(String),

    #[error("invalid timestamp: {0}")]
    InvalidTimestamp(String),

    #[error("sub-millisecond timestamp {0} ns cannot be losslessly converted to epoch_ms")]
    SubMillisecondPrecision(i128),

    #[error("invalid contract spec: {0}")]
    InvalidContractSpec(String),

    #[error("cannot transition order {client_order_id} from {from} to {to}")]
    InvalidOrderTransition {
        client_order_id: String,
        from: String,
        to: String,
    },

    #[error("invalid order: {0}")]
    InvalidOrder(String),

    #[error("invalid market event: {0}")]
    InvalidEvent(String),

    #[error("unsupported event schema version: {0}")]
    UnsupportedSchemaVersion(u16),

    #[error("sequence gap: expected {expected}, received {received}")]
    SequenceGap { expected: u64, received: u64 },

    #[error("order book is invalidated by a sequence gap; a fresh snapshot is required")]
    SnapshotRequired,

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("arithmetic error: {0}")]
    Arithmetic(String),
}

impl From<serde_json::Error> for QuantError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}
