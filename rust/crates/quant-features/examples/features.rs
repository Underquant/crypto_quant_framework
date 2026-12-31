//! Compute incremental feature bars from a JSONL file of `EventEnvelope`s.
//!
//! Example:
//! ```bash
//! cargo run --release -p quant-features --example features -- \
//!   --input fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5
//! ```
//! Each emitted bar is printed as one compact JSON line on stdout; a summary
//! line is printed to stderr.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use quant_features::{FeatureConfig, FeatureEngine, FeatureInterval};

#[derive(Debug, Parser)]
#[command(about = "Incremental order-flow features from a JSONL event stream")]
struct Cli {
    /// Input JSONL file with one EventEnvelope JSON per line.
    #[arg(long)]
    input: PathBuf,
    /// Feature bar interval: 100ms, 250ms, 500ms, 1s, 5s, 15s, 1m, 5m, 15m.
    #[arg(long, default_value = "1s")]
    interval: String,
    /// Number of book levels for multi-level OFI and depth imbalance.
    #[arg(long, default_value_t = 5)]
    depth_levels: usize,
    /// Rolling funding observations for the funding z-score.
    #[arg(long, default_value_t = 30)]
    funding_window: usize,
    /// Rolling bars for cross-venue lead-lag.
    #[arg(long, default_value_t = 20)]
    cross_venue_window: usize,
    /// Lead lag in bars for cross-venue pairs.
    #[arg(long, default_value_t = 1)]
    cross_venue_lag: usize,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("features error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let interval: FeatureInterval = cli.interval.parse()?;
    let config = FeatureConfig::new(interval)
        .with_depth_levels(cli.depth_levels)
        .with_funding_window(cli.funding_window)
        .with_cross_venue_window(cli.cross_venue_window)
        .with_cross_venue_lag(cli.cross_venue_lag);
    let mut engine = FeatureEngine::new(config)?;

    let file = File::open(&cli.input)?;
    let reader = BufReader::new(file);
    let mut event_count = 0_usize;
    let mut bar_count = 0_usize;
    let mut symbols = BTreeSet::new();

    for (line_index, line) in reader.lines().enumerate() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        event_count += 1;
        let emitted = engine
            .on_envelope_json(trimmed)
            .map_err(|error| format!("line {}: {error}", line_index + 1))?;
        for bar in emitted {
            symbols.insert(bar.symbol.canonical());
            println!("{}", serde_json::to_string(&bar)?);
            bar_count += 1;
        }
    }
    for bar in engine.finish()? {
        symbols.insert(bar.symbol.canonical());
        println!("{}", serde_json::to_string(&bar)?);
        bar_count += 1;
    }

    eprintln!(
        "{{\"events\":{event_count},\"bars\":{bar_count},\"symbols\":{},\"interval\":\"{}\"}}",
        symbols.len(),
        interval
    );
    Ok(())
}
