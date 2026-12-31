//! Incremental feature engine with deterministic bar emission.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rust_decimal::Decimal;

use quant_core::InstrumentId;
use quant_events::{EventEnvelope, MarketEvent};
use quant_orderbook::SequencePolicy;

use crate::config::{CrossVenuePair, FeatureConfig};
use crate::error::{FeatureError, Result};
use crate::interval::FeatureInterval;
use crate::math::{div, pearson, sub};
use crate::state::{BarAccumulator, SymbolState};
use crate::values::FeatureBar;

/// Online, event-time incremental feature engine.
///
/// Feed validated [`EventEnvelope`]s in non-decreasing effective exchange
/// timestamp order (`exchange_ts_ns` when present, else `receive_ts_ns`).
/// Completed bars are emitted as soon as a later event crosses their exclusive
/// `window_close_ns` boundary; [`FeatureEngine::finish`] flushes the final open
/// bar(s). Only bars that contain at least one book/trade/funding/OI event are
/// emitted (no empty bars are synthesized).
///
/// All features are causal: an emitted bar only depends on events with
/// effective timestamp inside its window or earlier. [`compute_batch`] runs the
/// exact same engine over a slice and therefore produces bit-identical values
/// to an online stream fed event by event.
#[derive(Clone, Debug)]
pub struct FeatureEngine {
    config: FeatureConfig,
    states: BTreeMap<InstrumentId, SymbolState>,
    pairs_by_follower: BTreeMap<InstrumentId, CrossVenuePair>,
    pair_samples: BTreeMap<InstrumentId, VecDeque<(Decimal, Decimal)>>,
    last_ts_ns: Option<i128>,
}

impl FeatureEngine {
    /// Validate `config` and create an empty engine.
    pub fn new(config: FeatureConfig) -> Result<Self> {
        config.validate()?;
        let mut pairs_by_follower = BTreeMap::new();
        let mut pair_samples = BTreeMap::new();
        for pair in &config.cross_venue_pairs {
            pairs_by_follower.insert(pair.follower.clone(), pair.clone());
            pair_samples.insert(pair.follower.clone(), VecDeque::new());
        }
        tracing::debug!(
            interval = %config.interval,
            depth_levels = config.depth_levels,
            funding_window = config.funding_window,
            cross_venue_window = config.cross_venue_window,
            cross_venue_pairs = config.cross_venue_pairs.len(),
            "feature engine initialized"
        );
        Ok(Self {
            config,
            states: BTreeMap::new(),
            pairs_by_follower,
            pair_samples,
            last_ts_ns: None,
        })
    }

    /// Active configuration.
    #[must_use]
    pub const fn config(&self) -> &FeatureConfig {
        &self.config
    }

    /// Last accepted effective event timestamp (nanoseconds).
    #[must_use]
    pub const fn last_ts_ns(&self) -> Option<i128> {
        self.last_ts_ns
    }

    /// Drop all per-symbol state and bar history, returning the engine to its
    /// initial state (configuration is kept).
    pub fn reset(&mut self) {
        self.states.clear();
        for samples in self.pair_samples.values_mut() {
            samples.clear();
        }
        self.last_ts_ns = None;
    }

    /// Feed one validated event envelope and return any bars completed by it.
    pub fn on_envelope(&mut self, envelope: &EventEnvelope) -> Result<Vec<FeatureBar>> {
        envelope.validate()?;
        let effective_ts = effective_timestamp_ns(envelope);
        if let Some(last_ns) = self.last_ts_ns {
            if effective_ts < last_ns {
                let symbol = envelope
                    .payload
                    .symbol()
                    .map_or_else(|| "<global>".to_owned(), InstrumentId::canonical);
                return Err(FeatureError::OutOfOrderTimestamp {
                    symbol,
                    last_ns,
                    received_ns: effective_ts,
                });
            }
        }
        self.last_ts_ns = Some(effective_ts);

        // Close every bar whose exclusive close boundary has been reached
        // before applying the new event to its own bucket.
        let emitted = self.close_due_bars(effective_ts)?;
        let interval = self.config.interval;
        let depth_levels = self.config.depth_levels;
        let funding_window = self.config.funding_window;

        match &envelope.payload {
            MarketEvent::OrderBookSnapshot(snapshot) => {
                let symbol = snapshot.symbol.clone();
                let state = self.state_mut(&symbol);
                state.ensure_bar(effective_ts, interval)?;
                state.on_snapshot(snapshot, depth_levels)?;
            }
            MarketEvent::OrderBookDelta(delta) => {
                let symbol = delta.symbol.clone();
                let state = self.state_mut(&symbol);
                state.ensure_bar(effective_ts, interval)?;
                state.on_delta(delta, depth_levels)?;
            }
            MarketEvent::TradeTick(trade) => {
                let symbol = trade.symbol.clone();
                let state = self.state_mut(&symbol);
                state.ensure_bar(effective_ts, interval)?;
                state.on_trade(trade, effective_ts)?;
            }
            MarketEvent::FundingEvent(funding) => {
                let symbol = funding.symbol.clone();
                let state = self.state_mut(&symbol);
                state.ensure_bar(effective_ts, interval)?;
                state.on_funding(funding.funding_rate, funding_window)?;
            }
            MarketEvent::OpenInterest(open_interest) => {
                let symbol = open_interest.symbol.clone();
                let state = self.state_mut(&symbol);
                state.ensure_bar(effective_ts, interval)?;
                state.on_open_interest(open_interest.open_interest)?;
            }
            MarketEvent::Gap(gap) => {
                if let Some(state) = self.states.get_mut(&gap.symbol) {
                    tracing::warn!(
                        symbol = %gap.symbol.canonical(),
                        expected = gap.expected_sequence,
                        received = gap.received_sequence,
                        missing = gap.missing_count,
                        "gap event invalidated feature book state until snapshot"
                    );
                    state.reset_book();
                }
            }
            // Connection state, candles, metadata and liquidations do not
            // affect the feature formulas in P5; they still advance the clock.
            MarketEvent::ConnectionState(_)
            | MarketEvent::Candle(_)
            | MarketEvent::InstrumentMetadata(_)
            | MarketEvent::Liquidation(_) => {}
        }
        Ok(emitted)
    }

    /// Feed many envelopes in order (equivalent to calling [`Self::on_envelope`]
    /// repeatedly and concatenating the emitted bars).
    pub fn on_envelopes(&mut self, envelopes: &[EventEnvelope]) -> Result<Vec<FeatureBar>> {
        let mut emitted = Vec::new();
        for envelope in envelopes {
            emitted.extend(self.on_envelope(envelope)?);
        }
        Ok(emitted)
    }

    /// Parse one JSON envelope and process it.
    pub fn on_envelope_json(&mut self, json: &str) -> Result<Vec<FeatureBar>> {
        let envelope: EventEnvelope = serde_json::from_str(json)?;
        self.on_envelope(&envelope)
    }

    /// Parse a JSON array of envelopes and process them in order.
    pub fn on_envelopes_json(&mut self, json: &str) -> Result<Vec<FeatureBar>> {
        let envelopes: Vec<EventEnvelope> = serde_json::from_str(json)?;
        self.on_envelopes(&envelopes)
    }

    /// Flush and emit all currently open bars (deterministic order: close time,
    /// then symbol canonical key). Calling it again with no new events yields
    /// an empty vector.
    pub fn finish(&mut self) -> Result<Vec<FeatureBar>> {
        let symbols: Vec<InstrumentId> = self
            .states
            .iter()
            .filter(|(_, state)| state.open_bar.is_some())
            .map(|(symbol, _)| symbol.clone())
            .collect();
        let mut bars = Vec::with_capacity(symbols.len());
        for symbol in symbols {
            let Some(bar) = self.states.get_mut(&symbol).and_then(SymbolState::take_bar) else {
                continue;
            };
            bars.push(self.finalize_bar(&symbol, bar)?);
        }
        sort_bars(&mut bars);
        Ok(bars)
    }

    fn policy_for(&self, symbol: &InstrumentId) -> SequencePolicy {
        self.config
            .symbol_sequence_policies
            .get(symbol)
            .copied()
            .unwrap_or(self.config.sequence_policy)
    }

    fn state_mut(&mut self, symbol: &InstrumentId) -> &mut SymbolState {
        let policy = self.policy_for(symbol);
        self.states
            .entry(symbol.clone())
            .or_insert_with(|| SymbolState::new(symbol.clone(), policy))
    }

    fn close_due_bars(&mut self, ts_ns: i128) -> Result<Vec<FeatureBar>> {
        let symbols: Vec<InstrumentId> = self
            .states
            .iter()
            .filter(|(_, state)| {
                state
                    .open_bar
                    .as_ref()
                    .is_some_and(|bar| bar.window_close_ns <= ts_ns)
            })
            .map(|(symbol, _)| symbol.clone())
            .collect();
        let mut bars = Vec::with_capacity(symbols.len());
        for symbol in symbols {
            let Some(bar) = self.states.get_mut(&symbol).and_then(SymbolState::take_bar) else {
                continue;
            };
            bars.push(self.finalize_bar(&symbol, bar)?);
        }
        sort_bars(&mut bars);
        Ok(bars)
    }

    fn finalize_bar(&mut self, symbol: &InstrumentId, bar: BarAccumulator) -> Result<FeatureBar> {
        let mut values = {
            let state = self.states.get(symbol).ok_or_else(|| {
                FeatureError::InvalidConfig(format!(
                    "missing state for symbol {}",
                    symbol.canonical()
                ))
            })?;
            state.build_values(&bar)?
        };

        // Cross-venue close mark: mid if available, otherwise last trade price.
        let close_mark = if values.mid_price > Decimal::ZERO {
            values.mid_price
        } else {
            values.last_trade_price
        };
        if close_mark > Decimal::ZERO {
            let keep = self
                .config
                .cross_venue_window
                .saturating_add(self.config.cross_venue_lag)
                .saturating_add(3);
            if let Some(state) = self.states.get_mut(symbol) {
                state.bar_closes.insert(bar.window_open_ns, close_mark);
                while state.bar_closes.len() > keep {
                    state.bar_closes.pop_first();
                }
            }
        }

        values.cross_venue_lead_lag = self.cross_venue_value(symbol, bar.window_open_ns)?;
        tracing::trace!(
            symbol = %symbol.canonical(),
            interval = %self.config.interval,
            window_open_ns = bar.window_open_ns,
            "feature bar finalized"
        );
        Ok(FeatureBar {
            symbol: symbol.clone(),
            interval: self.config.interval,
            window_open_ns: bar.window_open_ns,
            window_close_ns: bar.window_close_ns,
            values,
        })
    }

    fn cross_venue_value(&mut self, follower: &InstrumentId, open_ns: i128) -> Result<Decimal> {
        let Some(pair) = self.pairs_by_follower.get(follower).cloned() else {
            return Ok(Decimal::ZERO);
        };
        let duration_ns = self.config.interval.duration_ns();
        let lag_ns = duration_ns
            .checked_mul(self.config.cross_venue_lag as i128)
            .ok_or_else(|| FeatureError::Arithmetic("cross-venue lag overflow".into()))?;

        let new_sample = {
            let follower_closes = self.states.get(follower).map(|state| &state.bar_closes);
            let leader_closes = self.states.get(&pair.leader).map(|state| &state.bar_closes);
            match (follower_closes, leader_closes) {
                (Some(follower_map), Some(leader_map)) => {
                    let follower_previous = follower_map.get(&(open_ns - duration_ns)).copied();
                    let follower_current = follower_map.get(&open_ns).copied();
                    let leader_lag_close = leader_map.get(&(open_ns - lag_ns)).copied();
                    let leader_previous =
                        leader_map.get(&(open_ns - lag_ns - duration_ns)).copied();
                    match (
                        follower_previous,
                        follower_current,
                        leader_lag_close,
                        leader_previous,
                    ) {
                        (Some(f_prev), Some(f_cur), Some(l_cur), Some(l_prev))
                            if f_prev > Decimal::ZERO && l_prev > Decimal::ZERO =>
                        {
                            let leader_return = div(sub(l_cur, l_prev)?, l_prev)?;
                            let follower_return = div(sub(f_cur, f_prev)?, f_prev)?;
                            Some((leader_return, follower_return))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        };

        let window = self.config.cross_venue_window;
        let samples = self.pair_samples.entry(follower.clone()).or_default();
        if let Some(sample) = new_sample {
            samples.push_back(sample);
        }
        while samples.len() > window {
            samples.pop_front();
        }
        pearson(samples)
    }
}

/// Run the incremental engine over a slice of envelopes followed by
/// [`FeatureEngine::finish`], returning bars in deterministic emission order.
pub fn compute_batch(
    envelopes: &[EventEnvelope],
    config: FeatureConfig,
) -> Result<Vec<FeatureBar>> {
    let mut engine = FeatureEngine::new(config)?;
    let mut bars = engine.on_envelopes(envelopes)?;
    bars.extend(engine.finish()?);
    Ok(bars)
}

/// Parse a JSON array of envelopes and run [`compute_batch`].
pub fn compute_batch_json(json: &str, config: FeatureConfig) -> Result<Vec<FeatureBar>> {
    let envelopes: Vec<EventEnvelope> = serde_json::from_str(json)?;
    compute_batch(&envelopes, config)
}

/// Supported feature intervals (re-exported for convenience).
#[must_use]
pub fn supported_intervals() -> &'static [FeatureInterval] {
    &FeatureInterval::ALL
}

/// Set of configured follower symbols (useful for diagnostics/tests).
#[must_use]
pub fn follower_symbols(config: &FeatureConfig) -> BTreeSet<InstrumentId> {
    config
        .cross_venue_pairs
        .iter()
        .map(|pair| pair.follower.clone())
        .collect()
}

fn effective_timestamp_ns(envelope: &EventEnvelope) -> i128 {
    envelope.timestamps.exchange_ts_ns.map_or_else(
        || envelope.timestamps.receive_ts_ns.epoch_ns(),
        |exchange| exchange.epoch_ns(),
    )
}

fn sort_bars(bars: &mut [FeatureBar]) {
    bars.sort_by(|left, right| {
        left.window_close_ns
            .cmp(&right.window_close_ns)
            .then_with(|| left.symbol.canonical().cmp(&right.symbol.canonical()))
    });
}
