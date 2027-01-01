//! Feature-driven strategy adapter for the P5 `quant-features` engine.
//!
//! [`FeatureMomentumStrategy`] implements [`crate::Strategy::on_event`]: every
//! symbol-bearing event is forwarded to a [`quant_features::FeatureEngine`], and
//! whenever that produces a completed [`quant_features::FeatureBar`] for the current
//! symbol the chosen feature value is compared against a symmetric threshold to set
//! a target position. This is a deterministic integration example between the P5
//! feature engine and the P6 backtester — it is a reference strategy, not a claim of
//! profitability (see `docs/p6/DESIGN.md`).

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use quant_core::InstrumentId;
use quant_events::EventEnvelope;
use quant_features::{FeatureBar, FeatureConfig, FeatureEngine, FeatureInterval, FeatureValues};

use crate::error::{BacktestError, Result};
use crate::strategy::{MarketView, PortfolioView, Strategy};
use crate::types::StrategyAction;

/// Feature value used as the directional signal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureSignal {
    /// Order-flow imbalance accumulated over the bar.
    Ofi,
    /// Multi-level order-flow imbalance.
    MultiLevelOfi,
    /// Signed trade volume (buy - sell) within the bar.
    #[default]
    CvdDelta,
    /// `(buy - sell) / (buy + sell)` volume within the bar.
    TradeImbalance,
    /// Change in open interest during the bar.
    OiDelta,
}

impl FeatureSignal {
    /// Stable snake_case label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ofi => "ofi",
            Self::MultiLevelOfi => "multi_level_ofi",
            Self::CvdDelta => "cvd_delta",
            Self::TradeImbalance => "trade_imbalance",
            Self::OiDelta => "oi_delta",
        }
    }

    /// Extract the signal value from a completed feature bar.
    #[must_use]
    pub fn value(self, values: &FeatureValues) -> Decimal {
        match self {
            Self::Ofi => values.ofi,
            Self::MultiLevelOfi => values.multi_level_ofi,
            Self::CvdDelta => values.cvd_delta,
            Self::TradeImbalance => values.trade_imbalance,
            Self::OiDelta => values.oi_delta,
        }
    }
}

/// Deterministic feature-driven target strategy.
#[derive(Debug)]
pub struct FeatureMomentumStrategy {
    engine: FeatureEngine,
    signal: FeatureSignal,
    threshold: Decimal,
    quantity: Decimal,
    target: Option<Decimal>,
}

impl FeatureMomentumStrategy {
    /// Build a strategy with the given feature bar interval, signal, threshold and
    /// absolute target quantity.
    ///
    /// # Errors
    ///
    /// Returns [`BacktestError::InvalidScenario`] for an unknown interval, a
    /// non-positive quantity or a negative threshold.
    pub fn new(
        interval: &str,
        signal: FeatureSignal,
        threshold: Decimal,
        quantity: Decimal,
    ) -> Result<Self> {
        if quantity <= Decimal::ZERO {
            return Err(BacktestError::InvalidScenario(
                "feature_momentum quantity must be positive".into(),
            ));
        }
        if threshold < Decimal::ZERO {
            return Err(BacktestError::InvalidScenario(
                "feature_momentum threshold must be non-negative".into(),
            ));
        }
        let parsed = interval.parse::<FeatureInterval>().map_err(|error| {
            BacktestError::InvalidScenario(format!(
                "invalid feature_momentum interval {interval:?}: {error}"
            ))
        })?;
        let engine = FeatureEngine::new(FeatureConfig::new(parsed)).map_err(|error| {
            BacktestError::InvalidScenario(format!(
                "cannot create feature engine for interval {interval:?}: {error}"
            ))
        })?;
        Ok(Self {
            engine,
            signal,
            threshold,
            quantity,
            target: None,
        })
    }

    /// Convert one completed feature bar into a target change action.
    fn action_for_bar(
        &mut self,
        bar: &FeatureBar,
        symbol: &InstrumentId,
    ) -> Option<StrategyAction> {
        if &bar.symbol != symbol {
            return None;
        }
        let value = self.signal.value(&bar.values);
        let next_target = if value > self.threshold {
            Some(self.quantity)
        } else if value < -self.threshold {
            Some(-self.quantity)
        } else {
            self.target
        };
        let next_target = next_target?;
        if self.target == Some(next_target) {
            return None;
        }
        self.target = Some(next_target);
        Some(StrategyAction::Target {
            symbol: symbol.clone(),
            target_quantity: next_target,
        })
    }
}

impl Strategy for FeatureMomentumStrategy {
    fn on_market(
        &mut self,
        _market: &MarketView<'_>,
        _portfolio: &PortfolioView,
    ) -> std::result::Result<Vec<StrategyAction>, String> {
        // All decisions happen in `on_event` where the raw envelope is available.
        Ok(Vec::new())
    }

    fn on_event(
        &mut self,
        envelope: &EventEnvelope,
        market: &MarketView<'_>,
        _portfolio: &PortfolioView,
    ) -> std::result::Result<Vec<StrategyAction>, String> {
        let bars = self
            .engine
            .on_envelope(envelope)
            .map_err(|error| format!("feature engine error: {error}"))?;
        let mut actions = Vec::new();
        for bar in &bars {
            if let Some(action) = self.action_for_bar(bar, market.symbol) {
                actions.push(action);
            }
        }
        Ok(actions)
    }

    fn name(&self) -> &str {
        "feature_momentum"
    }
}
