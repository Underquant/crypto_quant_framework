//! CLI example: ingest a JSONL file of `EventEnvelope` records into a
//! `quant-storage` root directory.
//!
//! Usage:
//!
//! ```text
//! cargo run -p quant-storage --example ingest -- --input fixtures/p4/sample_events.jsonl --root /tmp/p4_store
//! ```
//!
//! One JSON object per input line is parsed as `quant_events::EventEnvelope`,
//! validated and appended to a [`ParquetStore`] (raw + standardized layers).
//! On success a single-line JSON summary is printed to stdout:
//!
//! ```json
//! {"events":13,"stored":13,"duplicates":0,"files":12,"rows":32}
//! ```
//!
//! `--compression <snappy|zstd|uncompressed>`, `--no-dedup` and `--no-raw`
//! mirror the [`StorageConfig`] builder methods.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;

use quant_events::EventEnvelope;
use quant_storage::{Compression, ParquetStore, StorageConfig};

const USAGE: &str = "usage: ingest --input <events.jsonl> --root <dir> [--compression snappy|zstd|uncompressed] [--no-dedup] [--no-raw]";

struct Args {
    input: PathBuf,
    root: PathBuf,
    compression: Compression,
    dedup: bool,
    raw_enabled: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut input: Option<PathBuf> = None;
    let mut root: Option<PathBuf> = None;
    let mut compression = Compression::default();
    let mut dedup = true;
    let mut raw_enabled = true;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--input requires a path".to_owned())?;
                input = Some(PathBuf::from(value));
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--root requires a directory".to_owned())?;
                root = Some(PathBuf::from(value));
            }
            "--compression" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--compression requires a value".to_owned())?;
                compression = value
                    .parse::<Compression>()
                    .map_err(|err| err.to_string())?;
            }
            "--no-dedup" => dedup = false,
            "--no-raw" => raw_enabled = false,
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        }
    }

    let input = input.ok_or_else(|| format!("missing --input\n{USAGE}"))?;
    let root = root.ok_or_else(|| format!("missing --root\n{USAGE}"))?;
    Ok(Args {
        input,
        root,
        compression,
        dedup,
        raw_enabled,
    })
}

fn load_envelopes(path: &PathBuf) -> Result<Vec<EventEnvelope>, String> {
    let file = File::open(path).map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let reader = BufReader::new(file);
    let mut envelopes = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line.map_err(|err| format!("{}: read error: {err}", path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let envelope: EventEnvelope = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "{}:{}: invalid EventEnvelope JSON: {err}",
                path.display(),
                index + 1
            )
        })?;
        envelope.validate().map_err(|err| {
            format!(
                "{}:{}: invalid EventEnvelope: {err}",
                path.display(),
                index + 1
            )
        })?;
        envelopes.push(envelope);
    }
    Ok(envelopes)
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let envelopes = load_envelopes(&args.input)?;

    let config = StorageConfig::new(&args.root)
        .with_compression(args.compression)
        .with_dedup(args.dedup)
        .with_raw_enabled(args.raw_enabled);
    let mut store = ParquetStore::open(config).map_err(|err| err.to_string())?;
    let report = store
        .append_envelopes(&envelopes)
        .map_err(|err| err.to_string())?;

    let summary = serde_json::json!({
        "events": envelopes.len(),
        "stored": report.events_stored,
        "duplicates": report.duplicates_skipped,
        "files": report.files_written,
        "rows": report.total_rows_written(),
    });
    let line = serde_json::to_string(&summary).map_err(|err| err.to_string())?;
    println!("{line}");
    Ok(())
}

fn main() -> ExitCode {
    // `--help` prints usage to stdout and exits successfully.
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "-h" || arg == "--help")
    {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("ingest: {message}");
            ExitCode::from(2)
        }
    }
}
