//! P6 deterministic event-driven backtest engine.
//!
//! `quant-backtest` replays a chronological stream of versioned
//! [`quant_events::EventEnvelope`] market events through a [`Strategy`] with an
//! explicit canonical clock and simulates execution against a configurable market
//! microstructure model:
//!
//! * **Clock & latency** — canonical event timestamps are venue timestamps plus a
//!   per-venue clock offset; orders incur configurable global/venue/symbol latency
//!   before they arrive at the matching venue. Resting orders can expire via TTL.
//! * **Execution** — market orders walk a usable L2 book (or fall back to a fixed-bps
//!   adverse slippage model); limit orders cross the book when marketable, otherwise
//!   rest with an explicit queue position that is consumed by candle-range touches,
//!   trade prints and book updates. Orders support partial fills, IOC, FOK and GTC,
//!   and every strategy order produces one auditable [`OrderReport`] (including
//!   rejected/canceled/expired orders).
//! * **Costs & funding** — maker/taker fee schedule, slippage, contract multipliers
//!   and UTC-aligned perpetual funding settlement with per-symbol rate history.
//! * **Accounting** — [`AccountingMode::Cash`] reproduces the legacy Python
//!   `backtest.engine` full-notional cash ledger; [`AccountingMode::Margin`] adds a
//!   perpetual margin ledger with initial-margin admission, mark-to-market equity and
//!   maintenance-margin forced liquidation.
//! * **Cross-venue** — per-venue latency, clock offsets and `pair_id` links allow
//!   two-legged cross-exchange scenarios with independent leg delays.
//! * **Metrics & replay hash** — PnL/risk metrics (total return, max drawdown, Sharpe,
//!   win rate, profit factor, fees, funding, turnover, order/fill counts) and a
//!   deterministic 128-bit FNV-1a [`BacktestResult::replay_hash`] over the canonical
//!   outputs so replaying the same scenario (in one chunk or many) hashes identically.
//!
//! The engine is a simulation/accounting tool: it does not claim or estimate strategy
//! profitability, and it never talks to a real venue or touches real funds.
//!
//! # Runnable example
//!
//! Replay the committed P6 golden scenario (JSON scenario + JSONL events) and check
//! its deterministic replay hash:
//!
//! ```
//! use quant_backtest::Scenario;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let scenario = Scenario::from_json_str(include_str!(
//!     "../../../../fixtures/p6/scenario.json"
//! ))?
//! .with_events_jsonl_str(include_str!("../../../../fixtures/p6/events.jsonl"))?;
//! let result = scenario.run()?;
//! assert_eq!(result.events_processed, 5);
//! assert_eq!(result.replay_hash, "c6370382d9acc7d3d5ec07cffec6d9b8");
//! assert_eq!(result.metrics.num_trades, 0);
//! # Ok(())
//! # }
//! ```
//!
//! With the default `storage` feature, events can also be loaded from the lossless
//! raw layer of a `quant_storage` Parquet store:
//!
//! ```no_run
//! # #[cfg(feature = "storage")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use quant_backtest::{QueryFilter, Scenario};
//! let scenario = Scenario::from_json_file("scenario.json")?
//!     .with_storage_events("data/store", &QueryFilter::new().with_venue("binance"))?;
//! let result = scenario.run()?;
//! println!("{}", result.replay_hash);
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "storage"))]
//! # fn main() {}
//! ```

#![forbid(unsafe_code)]

pub mod cli;
pub mod config;
pub mod engine;
pub mod error;
#[cfg(feature = "features")]
pub mod feature_strategy;
pub mod hash;
mod math;
pub mod metrics;
pub mod scenario;
#[cfg(feature = "storage")]
pub mod storage;
pub mod strategy;
pub mod types;

#[cfg(feature = "storage")]
pub use cli::StorageOptions;
pub use cli::{execute, RunOptions, RunOutput};
pub use config::{AccountingMode, BacktestConfig, FeeSchedule, RiskLimits, SlippageConfig};
pub use engine::BacktestEngine;
pub use error::{BacktestError, Result};
#[cfg(feature = "features")]
pub use feature_strategy::{FeatureMomentumStrategy, FeatureSignal};
pub use hash::compute_replay_hash;
pub use metrics::{compute_metrics, BacktestMetrics};
pub use quant_orderbook::SequencePolicy;
#[cfg(feature = "storage")]
pub use quant_storage::QueryFilter;
pub use scenario::{
    load_events_jsonl, parse_events_jsonl, run_scenario, run_scenario_json, Scenario,
};
#[cfg(feature = "storage")]
pub use storage::load_storage_envelopes;
pub use strategy::{
    BookView, MarketEventKind, MarketView, PortfolioView, PositionView, ScriptedOrderStrategy,
    ScriptedTargetStrategy, Strategy, StrategySpec,
};
pub use types::{
    BacktestResult, CancelReason, EquityPoint, Fill, FillKind, OrderReport, OrderRequest,
    PositionSide, PositionSnapshot, RejectReason, StrategyAction,
};
