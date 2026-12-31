//! Configuration for the incremental feature engine.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use quant_core::InstrumentId;
use quant_orderbook::SequencePolicy;

use crate::error::{FeatureError, Result};
use crate::interval::FeatureInterval;

/// Default number of book levels used by multi-level OFI and depth imbalance.
pub const DEFAULT_DEPTH_LEVELS: usize = 5;
/// Maximum supported depth (bounds per-update work and memory).
pub const MAX_DEPTH_LEVELS: usize = 50;
/// Default rolling window (in funding observations) for the funding z-score.
pub const DEFAULT_FUNDING_WINDOW: usize = 30;
/// Minimum observations required before a funding z-score is emitted.
pub const MIN_FUNDING_WINDOW: usize = 3;
/// Default rolling window (in completed bars) for cross-venue lead-lag correlation.
pub const DEFAULT_CROSS_VENUE_WINDOW: usize = 20;
/// Default lead-lag in bars: `leader` return at bar `t - lag` vs `follower` return at bar `t`.
pub const DEFAULT_CROSS_VENUE_LAG: usize = 1;
/// Minimum rolling window for cross-venue lead-lag.
pub const MIN_CROSS_VENUE_WINDOW: usize = 3;

/// One cross-venue lead-lag relationship.
///
/// For each completed bar of `follower`, the engine pairs the `leader` return
/// from `lag` bars earlier with the `follower` return of the current bar and
/// reports the rolling Pearson correlation over the configured window.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CrossVenuePair {
    /// Reference (leading) instrument.
    pub leader: InstrumentId,
    /// Target (following) instrument carrying the `cross_venue_lead_lag` value.
    pub follower: InstrumentId,
}

impl CrossVenuePair {
    /// Construct a leader/follower pair.
    #[must_use]
    pub const fn new(leader: InstrumentId, follower: InstrumentId) -> Self {
        Self { leader, follower }
    }
}

/// Configuration for [`crate::FeatureEngine`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureConfig {
    /// Bar aggregation interval (100ms to 15m).
    pub interval: FeatureInterval,
    /// Number of book levels for multi-level OFI and depth imbalance.
    pub depth_levels: usize,
    /// Rolling window of funding observations for the funding z-score.
    pub funding_window: usize,
    /// Rolling window of synchronized return pairs for cross-venue lead-lag.
    pub cross_venue_window: usize,
    /// Lead lag in bars (`>= 1` and `< cross_venue_window`).
    pub cross_venue_lag: usize,
    /// Configured leader/follower pairs; at most one pair per follower.
    pub cross_venue_pairs: Vec<CrossVenuePair>,
    /// Default order-book sequence policy for symbols without an override.
    pub sequence_policy: SequencePolicy,
    /// Per-symbol order-book sequence policy overrides (e.g. snapshot-only venues).
    pub symbol_sequence_policies: BTreeMap<InstrumentId, SequencePolicy>,
}

impl FeatureConfig {
    /// Start from defaults for the given interval.
    #[must_use]
    pub fn new(interval: FeatureInterval) -> Self {
        Self {
            interval,
            depth_levels: DEFAULT_DEPTH_LEVELS,
            funding_window: DEFAULT_FUNDING_WINDOW,
            cross_venue_window: DEFAULT_CROSS_VENUE_WINDOW,
            cross_venue_lag: DEFAULT_CROSS_VENUE_LAG,
            cross_venue_pairs: Vec::new(),
            sequence_policy: SequencePolicy::BinanceUsdm,
            symbol_sequence_policies: BTreeMap::new(),
        }
    }

    /// Set the number of book levels used by multi-level OFI and depth imbalance.
    #[must_use]
    pub const fn with_depth_levels(mut self, depth_levels: usize) -> Self {
        self.depth_levels = depth_levels;
        self
    }

    /// Set the rolling funding z-score window (observations).
    #[must_use]
    pub const fn with_funding_window(mut self, funding_window: usize) -> Self {
        self.funding_window = funding_window;
        self
    }

    /// Set the rolling cross-venue lead-lag window (bars).
    #[must_use]
    pub const fn with_cross_venue_window(mut self, cross_venue_window: usize) -> Self {
        self.cross_venue_window = cross_venue_window;
        self
    }

    /// Set the cross-venue lead lag in bars.
    #[must_use]
    pub const fn with_cross_venue_lag(mut self, cross_venue_lag: usize) -> Self {
        self.cross_venue_lag = cross_venue_lag;
        self
    }

    /// Append a leader/follower pair.
    #[must_use]
    pub fn with_cross_venue_pair(mut self, pair: CrossVenuePair) -> Self {
        self.cross_venue_pairs.push(pair);
        self
    }

    /// Set the default sequence policy.
    #[must_use]
    pub const fn with_sequence_policy(mut self, policy: SequencePolicy) -> Self {
        self.sequence_policy = policy;
        self
    }

    /// Override the sequence policy for one symbol.
    #[must_use]
    pub fn with_symbol_sequence_policy(
        mut self,
        symbol: InstrumentId,
        policy: SequencePolicy,
    ) -> Self {
        self.symbol_sequence_policies.insert(symbol, policy);
        self
    }

    /// Validate all configuration invariants.
    pub fn validate(&self) -> Result<()> {
        if self.depth_levels == 0 || self.depth_levels > MAX_DEPTH_LEVELS {
            return Err(FeatureError::InvalidConfig(format!(
                "depth_levels must be in 1..={MAX_DEPTH_LEVELS}, got {}",
                self.depth_levels
            )));
        }
        if self.funding_window < MIN_FUNDING_WINDOW {
            return Err(FeatureError::InvalidConfig(format!(
                "funding_window must be at least {MIN_FUNDING_WINDOW}, got {}",
                self.funding_window
            )));
        }
        if self.cross_venue_window < MIN_CROSS_VENUE_WINDOW {
            return Err(FeatureError::InvalidConfig(format!(
                "cross_venue_window must be at least {MIN_CROSS_VENUE_WINDOW}, got {}",
                self.cross_venue_window
            )));
        }
        if self.cross_venue_lag == 0 {
            return Err(FeatureError::InvalidConfig(
                "cross_venue_lag must be at least 1 bar".into(),
            ));
        }
        if self.cross_venue_lag >= self.cross_venue_window {
            return Err(FeatureError::InvalidConfig(format!(
                "cross_venue_lag ({}) must be smaller than cross_venue_window ({})",
                self.cross_venue_lag, self.cross_venue_window
            )));
        }
        let mut followers = BTreeSet::new();
        for pair in &self.cross_venue_pairs {
            pair.leader.validate()?;
            pair.follower.validate()?;
            if pair.leader == pair.follower {
                return Err(FeatureError::InvalidConfig(format!(
                    "cross-venue pair leader and follower must differ ({})",
                    pair.leader.canonical()
                )));
            }
            if !followers.insert(pair.follower.clone()) {
                return Err(FeatureError::InvalidConfig(format!(
                    "duplicate cross-venue follower {}",
                    pair.follower.canonical()
                )));
            }
        }
        for symbol in self.symbol_sequence_policies.keys() {
            symbol.validate()?;
        }
        Ok(())
    }
}
