//! Core exact-value models and multi-basis timestamps for the Rust quant engine.
//!
//! This crate mirrors the Python `core/` package and is exposed to Python through
//! `quant-py` (`crypto_quant_core`). All numeric market values are exact decimals;
//! timestamps carry UTC nanoseconds plus exchange/receive/processing/monotonic bases.

pub mod contract;
pub mod decimal;
pub mod error;
pub mod order;
pub mod precision;
pub mod symbol;
pub mod timestamp;

/// Schema version embedded in serialized event envelopes.
pub const SCHEMA_VERSION: u16 = 1;

pub use contract::{ContractSpec, FundingSchedule, MarginMode, PerpetualDetails, RiskParamSource};
pub use decimal::{decimal_from_str, decimal_to_string, Money, Price, Quantity};
pub use error::{QuantError, Result};
pub use order::{Order, OrderSide, OrderStatus, OrderType, TimeInForce};
pub use precision::{PrecisionRule, PrecisionSpec};
pub use symbol::{InstrumentId, MarketType, VenueId};
pub use timestamp::{monotonic_now_ns, EventTimestamps, TimestampNs, NS_PER_MS};
