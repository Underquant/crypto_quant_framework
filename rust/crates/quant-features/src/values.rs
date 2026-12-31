//! Output types of the feature engine.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use quant_core::InstrumentId;

use crate::interval::FeatureInterval;

/// Feature values for one completed bar of one instrument.
///
/// Decimal fields are exact; zero is used as the "not available / neutral"
/// value for bounded ratios, statistics and book features when the book is
/// unusable (for example after a sequence gap until a fresh snapshot).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureValues {
    /// Top-of-book Order Flow Imbalance accumulated over book updates in the bar.
    pub ofi: Decimal,
    /// Multi-level OFI summed over the top `depth_levels` levels per side.
    pub multi_level_ofi: Decimal,
    /// Order Book Imbalance `(bid_qty - ask_qty) / (bid_qty + ask_qty)` at bar close (top of book).
    pub obi: Decimal,
    /// Depth imbalance over the top `depth_levels` levels at bar close.
    pub depth_imbalance: Decimal,
    /// Microprice `(ask * bid_qty + bid * ask_qty) / (bid_qty + ask_qty)` at bar close.
    pub microprice: Decimal,
    /// Best ask minus best bid at bar close.
    pub spread: Decimal,
    /// Cumulative volume delta since engine start (or reset).
    pub cvd: Decimal,
    /// Signed trade volume (buy - sell) within this bar.
    pub cvd_delta: Decimal,
    /// Trade imbalance `(buy_volume - sell_volume) / (buy_volume + sell_volume)` within this bar.
    pub trade_imbalance: Decimal,
    /// Realized volatility `sqrt(sum(ln(p_t / p_{t-1})^2))` over trade-to-trade returns in the bar.
    pub realized_vol: Decimal,
    /// OLS slope of trade price versus milliseconds since bar open (price units per ms).
    pub slope: Decimal,
    /// Maximum peak-to-trough drawdown of top-`depth_levels` total depth within the bar,
    /// as a non-negative fraction of the running peak depth.
    pub liquidity_withdrawal: Decimal,
    /// Rolling Pearson correlation between leader return at `t - lag` and follower return at `t`
    /// (only populated on the configured follower symbol; zero otherwise).
    pub cross_venue_lead_lag: Decimal,
    /// Z-score of the latest funding rate versus the rolling funding window.
    pub funding_zscore: Decimal,
    /// Change in open interest during the bar (latest OI minus OI at bar open).
    pub oi_delta: Decimal,
    /// `oi_delta / oi_at_bar_open` (zero when the bar-open OI is zero or unknown).
    pub oi_delta_pct: Decimal,
    /// Mid price at bar close (last usable book mid).
    pub mid_price: Decimal,
    /// Last observed trade price at bar close (carried across bars).
    pub last_trade_price: Decimal,
    /// Number of trades aggregated in the bar.
    pub trade_count: u64,
    /// Total traded base volume in the bar.
    pub volume: Decimal,
    /// Whether the order book was usable at bar close.
    pub book_usable: bool,
}

/// A completed (or flushed) feature bar for one instrument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureBar {
    /// Instrument the bar belongs to.
    pub symbol: InstrumentId,
    /// Bar interval.
    pub interval: FeatureInterval,
    /// Inclusive start timestamp in UTC epoch nanoseconds.
    pub window_open_ns: i128,
    /// Exclusive end timestamp in UTC epoch nanoseconds.
    pub window_close_ns: i128,
    /// Feature values at the bar close.
    pub values: FeatureValues,
}

impl FeatureBar {
    /// Bar duration in nanoseconds (`window_close_ns - window_open_ns`).
    #[must_use]
    pub const fn duration_ns(&self) -> i128 {
        self.window_close_ns - self.window_open_ns
    }
}
