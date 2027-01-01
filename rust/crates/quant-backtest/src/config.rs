//! Backtest configuration: costs, latency, risk limits, accounting mode and clocks.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use quant_core::InstrumentId;
use quant_orderbook::SequencePolicy;

use crate::error::{BacktestError, Result};

/// How cash and positions are accounted for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingMode {
    /// Full-notional cash ledger: buying deducts `quantity * price * multiplier` from
    /// cash, selling credits it; equity is `cash + sum(quantity * mark * multiplier)`.
    ///
    /// This mirrors the legacy Python `backtest.engine` ledger (spot-style accounting)
    /// and is the default so baseline comparisons are exact. Margin/leverage and
    /// liquidation checks are **not** applied in this mode.
    #[default]
    Cash,
    /// Derivative margin ledger (perpetual only): wallet cash is only debited by fees,
    /// funding and realized PnL; unrealized PnL is marked to market and equity is
    /// `cash + unrealized_pnl`. Enforces initial-margin admission, maintenance-margin
    /// liquidation and leverage limits.
    Margin,
}

/// Linear maker/taker fee schedule applied to fill notional.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeeSchedule {
    /// Fee rate charged on maker fills (resting limit orders).
    pub maker_fee_rate: Decimal,
    /// Fee rate charged on taker fills (market orders and marketable limit orders).
    pub taker_fee_rate: Decimal,
}

impl Default for FeeSchedule {
    fn default() -> Self {
        Self {
            maker_fee_rate: Decimal::new(2, 4), // 0.0002
            taker_fee_rate: Decimal::new(5, 4), // 0.0005
        }
    }
}

impl FeeSchedule {
    /// Rate for a fill (`is_maker` selects maker vs taker).
    #[must_use]
    pub const fn fee_rate(&self, is_maker: bool) -> Decimal {
        if is_maker {
            self.maker_fee_rate
        } else {
            self.taker_fee_rate
        }
    }
}

/// Slippage configuration for fills that cannot walk a usable L2 book.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlippageConfig {
    /// Fixed basis points applied against the trader when no usable book is available
    /// (buys fill higher, sells fill lower). Book-walking market orders do not add
    /// this on top of the walked average price.
    pub fallback_slippage_bps: Decimal,
}

impl Default for SlippageConfig {
    fn default() -> Self {
        Self {
            fallback_slippage_bps: Decimal::new(5, 0),
        }
    }
}

/// Pre-trade risk limits applied to every strategy-submitted order.
///
/// Defaults match the Python `DashboardRiskLimits` baseline so baseline scenarios
/// behave identically; raise them explicitly for larger backtests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskLimits {
    /// Maximum `|quantity * reference_price|` for one order (`None` disables).
    pub max_order_notional: Option<Decimal>,
    /// Maximum summed `|quantity * reference_price|` across all orders produced by one
    /// strategy decision (`None` disables).
    pub max_total_notional_per_decision: Option<Decimal>,
    /// Reject all new orders when cumulative realized + unrealized PnL is at or below
    /// `-daily_loss_limit` (`None` disables). In a backtest this behaves like a
    /// cumulative loss rail, matching the Python baseline's documented behaviour.
    pub daily_loss_limit: Option<Decimal>,
    /// Manual kill switch: when `true`, every order is rejected.
    pub trading_halted: bool,
    /// Maximum number of orders accepted from one strategy decision (batch larger than
    /// this is rejected in full, mirroring the dashboard rebalance rule).
    pub max_orders_per_decision: usize,
}

impl Default for RiskLimits {
    fn default() -> Self {
        Self {
            max_order_notional: Some(Decimal::new(2000, 0)),
            max_total_notional_per_decision: Some(Decimal::new(10_000, 0)),
            daily_loss_limit: Some(Decimal::new(1000, 0)),
            trading_halted: false,
            max_orders_per_decision: 20,
        }
    }
}

/// Complete backtest configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BacktestConfig {
    /// Starting wallet/cash balance in quote currency.
    pub initial_cash: Decimal,
    /// Informational quote asset name.
    pub quote_asset: String,
    /// Accounting mode (`Cash` matches the Python baseline; `Margin` enables leverage
    /// and liquidation for perpetual contracts).
    pub accounting: AccountingMode,
    /// Maker/taker fee schedule.
    pub fee_schedule: FeeSchedule,
    /// Fallback slippage when no usable order book exists.
    pub slippage: SlippageConfig,
    /// Default order submission latency in milliseconds (applies to both legs unless
    /// overridden per venue/symbol).
    pub latency_ms: u64,
    /// Per-venue latency overrides keyed by venue id (e.g. `"binance"`).
    pub venue_latency_ms: BTreeMap<String, u64>,
    /// Per-symbol latency overrides keyed by canonical symbol
    /// (`venue:BASE/QUOTE:MARKET_TYPE`).
    pub symbol_latency_ms: BTreeMap<String, u64>,
    /// Per-venue clock offsets added to venue event timestamps to obtain canonical
    /// backtest time (`canonical_ns = venue_ts_ns + offset_ns`).
    pub venue_clock_offset_ns: BTreeMap<String, i128>,
    /// Optional time-to-live for resting orders in milliseconds from arrival; `None`
    /// keeps GTC orders working until the end of the run.
    pub order_ttl_ms: Option<u64>,
    /// Settle perpetual funding at UTC-aligned boundaries (as defined by each
    /// contract's `FundingSchedule`).
    pub funding_enabled: bool,
    /// Flat funding rate used when no `FundingEvent` at-or-before the boundary exists.
    pub assumed_funding_rate: Decimal,
    /// Pre-trade risk limits.
    pub risk_limits: RiskLimits,
    /// Leverage used in [`AccountingMode::Margin`] (must be `> 0` and `<=` each
    /// perpetual contract's `max_leverage`).
    pub leverage: Decimal,
    /// Dust threshold below which a `StrategyAction::Target` delta is not traded.
    pub min_delta_quantity: Decimal,
    /// When `true` (default), resting limit orders can fill against a completed
    /// candle's `[low, high]` range for bars that close while the order is working.
    pub allow_candle_range_fills: bool,
    /// Optional bars-per-year annualization factor for the Sharpe ratio (e.g.
    /// `365 * 24` for hourly bars); `None` reports a per-bar Sharpe.
    pub bars_per_year: Option<Decimal>,
    /// Per-bar risk-free rate subtracted from returns before computing Sharpe.
    pub risk_free_rate_per_bar: Decimal,
    /// Default order-book sequence policy for L2 events (default Binance USD-M).
    pub sequence_policy: SequencePolicy,
    /// Per-symbol order-book sequence policy overrides keyed by canonical symbol.
    pub symbol_sequence_policies: BTreeMap<String, SequencePolicy>,
    /// Record one equity-curve point per processed event (default `true`). When
    /// `false`, only a single final point is recorded at [`crate::engine::BacktestEngine::finish`],
    /// which avoids per-event mark-to-market work and curve allocation for
    /// high-volume data replays; curve-dependent metrics then degenerate
    /// (`num_bars = 1`, `total_return_pct = 0`, `sharpe_ratio = None`) while cash,
    /// fills, orders and final equity remain exact.
    pub record_equity_curve: bool,
}

impl Default for BacktestConfig {
    fn default() -> Self {
        Self {
            initial_cash: Decimal::new(100_000, 0),
            quote_asset: "USDT".to_owned(),
            accounting: AccountingMode::Cash,
            fee_schedule: FeeSchedule::default(),
            slippage: SlippageConfig::default(),
            latency_ms: 0,
            venue_latency_ms: BTreeMap::new(),
            symbol_latency_ms: BTreeMap::new(),
            venue_clock_offset_ns: BTreeMap::new(),
            order_ttl_ms: None,
            funding_enabled: true,
            assumed_funding_rate: Decimal::ZERO,
            risk_limits: RiskLimits::default(),
            leverage: Decimal::ONE,
            min_delta_quantity: Decimal::ZERO,
            allow_candle_range_fills: true,
            bars_per_year: None,
            risk_free_rate_per_bar: Decimal::ZERO,
            sequence_policy: SequencePolicy::default(),
            symbol_sequence_policies: BTreeMap::new(),
            record_equity_curve: true,
        }
    }
}

impl BacktestConfig {
    /// Validate configuration invariants.
    pub fn validate(&self) -> Result<()> {
        if self.initial_cash.is_sign_negative() {
            return Err(BacktestError::InvalidConfig(
                "initial_cash must be non-negative".into(),
            ));
        }
        if self.fee_schedule.maker_fee_rate.is_sign_negative()
            || self.fee_schedule.maker_fee_rate > Decimal::ONE
        {
            return Err(BacktestError::InvalidConfig(
                "maker_fee_rate must be within [0, 1]".into(),
            ));
        }
        if self.fee_schedule.taker_fee_rate.is_sign_negative()
            || self.fee_schedule.taker_fee_rate > Decimal::ONE
        {
            return Err(BacktestError::InvalidConfig(
                "taker_fee_rate must be within [0, 1]".into(),
            ));
        }
        if self.slippage.fallback_slippage_bps.is_sign_negative() {
            return Err(BacktestError::InvalidConfig(
                "fallback_slippage_bps must be non-negative".into(),
            ));
        }
        if self.order_ttl_ms == Some(0) {
            return Err(BacktestError::InvalidConfig(
                "order_ttl_ms must be positive when set".into(),
            ));
        }
        if self.leverage.is_zero() || self.leverage.is_sign_negative() {
            return Err(BacktestError::InvalidConfig(
                "leverage must be positive".into(),
            ));
        }
        if self.min_delta_quantity.is_sign_negative() {
            return Err(BacktestError::InvalidConfig(
                "min_delta_quantity must be non-negative".into(),
            ));
        }
        if self
            .bars_per_year
            .is_some_and(|value| value.is_zero() || value.is_sign_negative())
        {
            return Err(BacktestError::InvalidConfig(
                "bars_per_year must be positive when set".into(),
            ));
        }
        if self.risk_limits.max_orders_per_decision == 0 {
            return Err(BacktestError::InvalidConfig(
                "max_orders_per_decision must be at least 1".into(),
            ));
        }
        for (label, value) in [
            ("max_order_notional", self.risk_limits.max_order_notional),
            (
                "max_total_notional_per_decision",
                self.risk_limits.max_total_notional_per_decision,
            ),
            ("daily_loss_limit", self.risk_limits.daily_loss_limit),
        ] {
            if value.is_some_and(|limit| limit.is_sign_negative()) {
                return Err(BacktestError::InvalidConfig(format!(
                    "{label} must be non-negative when set"
                )));
            }
        }
        if self
            .venue_latency_ms
            .keys()
            .any(|key| key.trim().is_empty())
        {
            return Err(BacktestError::InvalidConfig(
                "venue_latency_ms keys must be non-empty".into(),
            ));
        }
        if self
            .symbol_latency_ms
            .keys()
            .any(|key| key.trim().is_empty())
        {
            return Err(BacktestError::InvalidConfig(
                "symbol_latency_ms keys must be non-empty".into(),
            ));
        }
        if self
            .venue_clock_offset_ns
            .keys()
            .any(|key| key.trim().is_empty())
        {
            return Err(BacktestError::InvalidConfig(
                "venue_clock_offset_ns keys must be non-empty".into(),
            ));
        }
        Ok(())
    }

    /// Effective submission latency for a symbol (symbol override > venue override >
    /// global default), in milliseconds.
    #[must_use]
    pub fn latency_ms_for(&self, symbol: &InstrumentId) -> u64 {
        self.symbol_latency_ms
            .get(&symbol.canonical())
            .or_else(|| self.venue_latency_ms.get(symbol.venue.as_str()))
            .copied()
            .unwrap_or(self.latency_ms)
    }

    /// Clock offset (nanoseconds) added to venue timestamps for a symbol.
    #[must_use]
    pub fn clock_offset_ns_for(&self, symbol: &InstrumentId) -> i128 {
        self.venue_clock_offset_ns
            .get(symbol.venue.as_str())
            .copied()
            .unwrap_or(0)
    }

    /// Sequence policy for a symbol (symbol override > global default).
    #[must_use]
    pub fn sequence_policy_for(&self, symbol: &InstrumentId) -> SequencePolicy {
        self.symbol_sequence_policies
            .get(&symbol.canonical())
            .copied()
            .unwrap_or(self.sequence_policy)
    }
}
