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

#![forbid(unsafe_code)]

pub mod config;
pub mod engine;
pub mod error;
pub mod hash;
mod math;
pub mod metrics;
pub mod scenario;
pub mod strategy;
pub mod types;

pub use config::{AccountingMode, BacktestConfig, FeeSchedule, RiskLimits, SlippageConfig};
pub use engine::BacktestEngine;
pub use error::{BacktestError, Result};
pub use hash::compute_replay_hash;
pub use metrics::{compute_metrics, BacktestMetrics};
pub use quant_orderbook::SequencePolicy;
pub use scenario::{
    load_events_jsonl, parse_events_jsonl, run_scenario, run_scenario_json, Scenario,
};
pub use strategy::{
    BookView, MarketEventKind, MarketView, PortfolioView, PositionView, ScriptedOrderStrategy,
    ScriptedTargetStrategy, Strategy, StrategySpec,
};
pub use types::{
    BacktestResult, CancelReason, EquityPoint, Fill, FillKind, OrderReport, OrderRequest,
    PositionSide, PositionSnapshot, RejectReason, StrategyAction,
};
