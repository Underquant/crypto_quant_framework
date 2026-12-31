//! Run a JSON backtest scenario and print the deterministic result.
//!
//! Examples:
//! ```bash
//! cargo run --release -p quant-backtest --example backtest -- \
//!   --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl \
//!   --output /tmp/p6_result.json --expect-hash <hash>
//! ```
//! The full [`quant_backtest::BacktestResult`] is written as pretty JSON to `--output`
//! (or stdout when omitted); a compact summary line is printed to stderr so the result
//! stream can be piped safely.

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use quant_backtest::{load_events_jsonl, Scenario};

#[derive(Debug, Parser)]
#[command(about = "Deterministic event-driven backtest from a JSON scenario / JSONL events")]
struct Cli {
    /// Scenario JSON file (config + contracts + strategy [+ embedded events]).
    #[arg(long)]
    scenario: PathBuf,
    /// Optional JSONL file of EventEnvelope objects overriding embedded scenario events.
    #[arg(long)]
    events: Option<PathBuf>,
    /// Write the result JSON to this file instead of stdout.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Fail unless the recomputed replay hash equals this 32-hex-character value.
    #[arg(long)]
    expect_hash: Option<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("backtest error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let mut scenario = Scenario::from_json_file(&cli.scenario)?;
    if let Some(events_path) = &cli.events {
        scenario.events = load_events_jsonl(events_path)?;
    }
    let result = scenario.run()?;
    if let Some(expected) = &cli.expect_hash {
        if result.replay_hash != *expected {
            return Err(format!(
                "replay hash mismatch: expected {expected}, got {}",
                result.replay_hash
            )
            .into());
        }
    }
    let json = serde_json::to_string_pretty(&result)?;
    match &cli.output {
        Some(path) => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(path, &json)?;
        }
        None => println!("{json}"),
    }
    let summary = serde_json::json!({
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
    });
    eprintln!("{summary}");
    Ok(())
}
