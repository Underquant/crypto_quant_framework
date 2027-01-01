//! JSON scenario loading/running helpers (config + contracts + strategy + events).
//!
//! A scenario file is a single JSON object:
//!
//! ```json
//! {
//!   "config": { ... BacktestConfig ... },
//!   "contracts": [ ... ContractSpec ... ],
//!   "strategy": { "kind": "scripted_targets", "targets": { "0": "1" } },
//!   "events": [ ... EventEnvelope ... ]
//! }
//! ```
//!
//! `events` may be omitted when events are supplied separately as JSONL (one
//! [`EventEnvelope`] per non-empty line).

use std::fs;
use std::path::Path;

use quant_core::ContractSpec;
use quant_events::EventEnvelope;
use serde::{Deserialize, Serialize};

use crate::config::BacktestConfig;
use crate::engine::BacktestEngine;
use crate::error::{BacktestError, Result};
use crate::strategy::StrategySpec;
use crate::types::BacktestResult;

/// A complete backtest scenario.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Scenario {
    /// Engine configuration.
    pub config: BacktestConfig,
    /// Contract specifications (one per tradable symbol).
    pub contracts: Vec<ContractSpec>,
    /// Strategy specification (defaults to `noop`).
    pub strategy: StrategySpec,
    /// Input events (may be empty when events come from a separate JSONL file).
    pub events: Vec<EventEnvelope>,
}

impl Scenario {
    /// Parse a scenario from a JSON string.
    pub fn from_json_str(text: &str) -> Result<Self> {
        serde_json::from_str(text).map_err(BacktestError::from)
    }

    /// Load a scenario from a JSON file.
    pub fn from_json_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|error| {
            BacktestError::InvalidScenario(format!("cannot read {}: {error}", path.display()))
        })?;
        Self::from_json_str(&text)
    }

    /// Replace `events` with events parsed from JSONL text.
    pub fn with_events_jsonl_str(mut self, jsonl: &str) -> Result<Self> {
        self.events = parse_events_jsonl(jsonl)?;
        Ok(self)
    }

    /// Load events from a JSONL file and replace `events`.
    pub fn with_events_jsonl_file(mut self, path: impl AsRef<Path>) -> Result<Self> {
        self.events = load_events_jsonl(path)?;
        Ok(self)
    }

    /// Replace `events` with the raw-layer events recorded in a `quant-storage`
    /// Parquet store, ordered by canonical event time (including this scenario's
    /// per-venue clock offsets) and deduplicated by `event_id`.
    ///
    /// `filter` applies storage partition pruning (venue / market type / partition
    /// symbol) and half-open time bounds. Events are read from the lossless raw
    /// layer (`raw/.../envelope_json`), which requires the store to have been
    /// written with `raw_enabled = true` (the default).
    #[cfg(feature = "storage")]
    pub fn with_storage_events(
        mut self,
        root: impl AsRef<Path>,
        filter: &quant_storage::QueryFilter,
    ) -> Result<Self> {
        let offsets = |symbol: &quant_core::InstrumentId| self.config.clock_offset_ns_for(symbol);
        self.events = crate::storage::load_storage_envelopes_with_offsets(root, filter, offsets)?;
        Ok(self)
    }

    /// Run the scenario through the engine.
    pub fn run(&self) -> Result<BacktestResult> {
        run_scenario(self)
    }

    /// Render the scenario as pretty JSON.
    pub fn to_json_pretty(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

/// Parse events from JSONL text (blank lines ignored; line numbers are 1-based in
/// error messages).
pub fn parse_events_jsonl(text: &str) -> Result<Vec<EventEnvelope>> {
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event: EventEnvelope = serde_json::from_str(trimmed).map_err(|error| {
            BacktestError::InvalidScenario(format!(
                "invalid event JSON on line {}: {error}",
                index + 1
            ))
        })?;
        events.push(event);
    }
    Ok(events)
}

/// Load events from a JSONL file.
pub fn load_events_jsonl(path: impl AsRef<Path>) -> Result<Vec<EventEnvelope>> {
    let path = path.as_ref();
    let text = fs::read_to_string(path).map_err(|error| {
        BacktestError::InvalidScenario(format!("cannot read {}: {error}", path.display()))
    })?;
    parse_events_jsonl(&text)
}

/// Run a scenario: build the engine, feed all events in order and finalize.
pub fn run_scenario(scenario: &Scenario) -> Result<BacktestResult> {
    let mut engine = BacktestEngine::new(
        scenario.config.clone(),
        scenario.contracts.clone(),
        scenario.strategy.build()?,
    )?;
    engine.process_events(scenario.events.iter().cloned())?;
    engine.finish()
}

/// Parse a scenario JSON string and run it in one call.
pub fn run_scenario_json(text: &str) -> Result<BacktestResult> {
    Scenario::from_json_str(text)?.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_scenario_defaults_to_noop_and_validates() {
        let scenario = Scenario::from_json_str("{}").expect("parse");
        assert_eq!(scenario.contracts.len(), 0);
        assert_eq!(scenario.events.len(), 0);
        let result = scenario.run().expect("run");
        assert_eq!(result.events_processed, 0);
        assert_eq!(result.final_equity, scenario.config.initial_cash);
    }

    #[test]
    fn jsonl_parser_reports_line_numbers() {
        let error = parse_events_jsonl("\nnot-json").expect_err("must fail");
        let message = error.to_string();
        assert!(message.contains("line 2"), "{message}");
    }
}
