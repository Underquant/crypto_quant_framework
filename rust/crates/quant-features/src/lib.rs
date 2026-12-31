//! Incremental order-flow feature engine (P5).
//!
//! The crate computes fourteen order-flow / microstructure features per symbol
//! over fixed bars from 100ms to 15 minutes:
//!
//! * order book: OFI, multi-level OFI, OBI, depth imbalance, microprice, spread,
//!   liquidity withdrawal;
//! * trades: CVD, trade imbalance, realized volatility, price/time slope;
//! * derivatives / cross-venue: funding z-score, open-interest delta,
//!   cross-venue lead-lag correlation.
//!
//! [`FeatureEngine`] is strictly event-time incremental: each call to
//! [`FeatureEngine::on_envelope`] processes one validated envelope and returns
//! bars completed by that event. [`compute_batch`] drives the same engine over
//! a slice, guaranteeing offline/online parity. All numeric values are exact
//! [`rust_decimal::Decimal`] (no floating point).

mod config;
mod engine;
mod error;
mod interval;
mod math;
mod state;
mod values;

pub use config::{
    CrossVenuePair, FeatureConfig, DEFAULT_CROSS_VENUE_LAG, DEFAULT_CROSS_VENUE_WINDOW,
    DEFAULT_DEPTH_LEVELS, DEFAULT_FUNDING_WINDOW, MAX_DEPTH_LEVELS, MIN_CROSS_VENUE_WINDOW,
    MIN_FUNDING_WINDOW,
};
pub use engine::{
    compute_batch, compute_batch_json, follower_symbols, supported_intervals, FeatureEngine,
};
pub use error::{FeatureError, Result};
pub use interval::FeatureInterval;
pub use values::{FeatureBar, FeatureValues};
