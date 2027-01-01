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
//! stream can be piped safely. With the default `storage` feature, `--storage-root`
//! replays raw-layer events from a `quant-storage` Parquet store instead of
//! `--events`/scenario-embedded events.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[cfg(feature = "storage")]
use quant_backtest::cli::StorageOptions;
use quant_backtest::cli::{execute, RunOptions};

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
    /// Load events from the raw layer of a quant-storage Parquet root instead of
    /// scenario events / --events (requires the `storage` feature, default on).
    #[cfg(feature = "storage")]
    #[arg(long)]
    storage_root: Option<PathBuf>,
    /// Storage partition filter: venue (e.g. binance).
    #[cfg(feature = "storage")]
    #[arg(long, requires = "storage_root")]
    venue: Option<String>,
    /// Storage partition filter: symbol partition (e.g. BTC-USDT, not canonical).
    #[cfg(feature = "storage")]
    #[arg(long, requires = "storage_root")]
    symbol: Option<String>,
    /// Storage time filter: inclusive start in epoch nanoseconds.
    #[cfg(feature = "storage")]
    #[arg(long, requires = "storage_root")]
    start_ns: Option<i64>,
    /// Storage time filter: exclusive end in epoch nanoseconds.
    #[cfg(feature = "storage")]
    #[arg(long, requires = "storage_root")]
    end_ns: Option<i64>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let print_json = cli.output.is_none();
    let options = RunOptions {
        scenario: cli.scenario,
        events: cli.events,
        output: cli.output,
        expect_hash: cli.expect_hash,
        #[cfg(feature = "storage")]
        storage: cli.storage_root.map(|root| StorageOptions {
            root,
            venue: cli.venue,
            symbol: cli.symbol,
            start_ns: cli.start_ns,
            end_ns: cli.end_ns,
        }),
    };
    match execute(options) {
        Ok(output) => {
            if print_json {
                println!("{}", output.json);
            }
            eprintln!("{}", output.summary);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("backtest error: {error}");
            ExitCode::FAILURE
        }
    }
}
