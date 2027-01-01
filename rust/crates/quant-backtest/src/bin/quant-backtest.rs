//! Command-line front-end for the deterministic backtest engine.
//!
//! Mirrors the `backtest` example flags (`--scenario`, `--events`, `--output`,
//! `--expect-hash`, and with the `storage` feature `--storage-root`, `--venue`,
//! `--symbol`, `--start-ns`, `--end-ns`). The parsed options are executed by
//! [`quant_backtest::cli::execute`].

use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(feature = "storage")]
use quant_backtest::cli::StorageOptions;
use quant_backtest::cli::{execute, RunOptions};

const USAGE: &str = "usage: quant-backtest --scenario <json> [--events <jsonl>] [--output <file>] [--expect-hash <hex>] [--storage-root <dir> [--venue <v>] [--symbol <partition>] [--start-ns <ns>] [--end-ns <ns>]]";

struct Parsed {
    options: RunOptions,
    help: bool,
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_args() -> Result<Parsed, String> {
    let mut options = RunOptions::default();
    #[cfg(feature = "storage")]
    let mut storage = StorageOptions::default();
    let mut help = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => help = true,
            "--scenario" => options.scenario = PathBuf::from(next_value(&mut args, "--scenario")?),
            "--events" => options.events = Some(PathBuf::from(next_value(&mut args, "--events")?)),
            "--output" => options.output = Some(PathBuf::from(next_value(&mut args, "--output")?)),
            "--expect-hash" => {
                options.expect_hash = Some(next_value(&mut args, "--expect-hash")?);
            }
            #[cfg(feature = "storage")]
            "--storage-root" => {
                storage.root = PathBuf::from(next_value(&mut args, "--storage-root")?);
            }
            #[cfg(feature = "storage")]
            "--venue" => storage.venue = Some(next_value(&mut args, "--venue")?),
            #[cfg(feature = "storage")]
            "--symbol" => storage.symbol = Some(next_value(&mut args, "--symbol")?),
            #[cfg(feature = "storage")]
            "--start-ns" => {
                let value = next_value(&mut args, "--start-ns")?;
                storage.start_ns = Some(value.parse::<i64>().map_err(|_| "invalid --start-ns")?);
            }
            #[cfg(feature = "storage")]
            "--end-ns" => {
                let value = next_value(&mut args, "--end-ns")?;
                storage.end_ns = Some(value.parse::<i64>().map_err(|_| "invalid --end-ns")?);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    #[cfg(feature = "storage")]
    if !storage.root.as_os_str().is_empty() {
        options.storage = Some(storage);
    }
    if help {
        return Ok(Parsed { options, help });
    }
    if options.scenario.as_os_str().is_empty() {
        return Err("missing --scenario".into());
    }
    Ok(Parsed { options, help })
}

fn main() -> ExitCode {
    let parsed = match parse_args() {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("backtest error: {message}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    if parsed.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let print_json = parsed.options.output.is_none();
    match execute(parsed.options) {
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
