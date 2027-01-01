//! Shared execution path for the `quant-backtest` example and binary.
//!
//! Both front-ends parse command-line arguments and call [`execute`], so scenario
//! loading, JSONL/storage event selection, hash verification, result output and the
//! machine-readable stderr summary behave identically.

use std::fs;
use std::path::PathBuf;

use serde_json::json;

use crate::error::{BacktestError, Result};
use crate::scenario::{load_events_jsonl, Scenario};

/// Event source selection for a `quant-storage` Parquet root (`storage` feature).
#[cfg(feature = "storage")]
#[derive(Clone, Debug, Default)]
pub struct StorageOptions {
    /// Root directory containing `raw/...` (and `standardized/...`).
    pub root: PathBuf,
    /// Venue partition filter (e.g. `binance`).
    pub venue: Option<String>,
    /// Partition symbol filter (e.g. `BTC-USDT`; not the canonical id).
    pub symbol: Option<String>,
    /// Inclusive lower timestamp bound in epoch nanoseconds.
    pub start_ns: Option<i64>,
    /// Exclusive upper timestamp bound in epoch nanoseconds.
    pub end_ns: Option<i64>,
}

/// Options for one backtest CLI execution.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Scenario JSON file (config + contracts + strategy [+ embedded events]).
    pub scenario: PathBuf,
    /// Optional JSONL event file overriding embedded scenario events.
    pub events: Option<PathBuf>,
    /// Write the pretty result JSON here instead of returning it for stdout.
    pub output: Option<PathBuf>,
    /// Fail unless the recomputed replay hash equals this value.
    pub expect_hash: Option<String>,
    /// Optional `quant-storage` raw-layer event source (feature `storage`).
    #[cfg(feature = "storage")]
    pub storage: Option<StorageOptions>,
}

/// Result of a successful CLI execution.
#[derive(Clone, Debug)]
pub struct RunOutput {
    /// Pretty-printed JSON result (also written to `RunOptions::output` when set).
    pub json: String,
    /// Compact one-line JSON summary for stderr.
    pub summary: String,
}

/// Execute a scenario file and produce its result JSON and summary line.
pub fn execute(options: RunOptions) -> Result<RunOutput> {
    let mut scenario = Scenario::from_json_file(&options.scenario)?;
    if let Some(events_path) = &options.events {
        scenario.events = load_events_jsonl(events_path)?;
    }
    #[cfg(feature = "storage")]
    if let Some(storage) = &options.storage {
        let mut filter = quant_storage::QueryFilter::new();
        if let Some(venue) = &storage.venue {
            filter = filter.with_venue(venue.clone());
        }
        if let Some(symbol) = &storage.symbol {
            filter = filter.with_symbol(symbol.clone());
        }
        if let Some(start_ns) = storage.start_ns {
            filter = filter.with_start_ns(start_ns);
        }
        if let Some(end_ns) = storage.end_ns {
            filter = filter.with_end_ns(end_ns);
        }
        scenario = scenario.with_storage_events(&storage.root, &filter)?;
    }
    let result = scenario.run()?;
    if let Some(expected) = &options.expect_hash {
        if result.replay_hash != *expected {
            return Err(BacktestError::HashMismatch {
                expected: expected.clone(),
                actual: result.replay_hash.clone(),
            });
        }
    }
    let json = serde_json::to_string_pretty(&result)?;
    if let Some(path) = &options.output {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| {
                    BacktestError::InvalidScenario(format!(
                        "cannot create output directory {}: {error}",
                        parent.display()
                    ))
                })?;
            }
        }
        fs::write(path, &json).map_err(|error| {
            BacktestError::InvalidScenario(format!(
                "cannot write result file {}: {error}",
                path.display()
            ))
        })?;
    }
    let summary = json!({
        "replay_hash": result.replay_hash,
        "events": result.events_processed,
        "strategy_invocations": result.strategy_invocations,
        "orders": result.orders.len(),
        "fills": result.fills.len(),
        "warnings": result.warnings.len(),
        "final_cash": result.final_cash,
        "final_equity": result.final_equity,
        "total_return_pct": result.metrics.total_return_pct,
        "max_drawdown_pct": result.metrics.max_drawdown_pct,
        "num_trades": result.metrics.num_trades,
    })
    .to_string();
    Ok(RunOutput { json, summary })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_scenario_file_is_reported() {
        let error = execute(RunOptions {
            scenario: PathBuf::from("/definitely/not/a/scenario.json"),
            ..RunOptions::default()
        })
        .expect_err("must fail");
        assert!(error.to_string().contains("cannot read"), "{error}");
    }
}
