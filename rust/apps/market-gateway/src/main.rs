//! Public market-data gateway CLI entry point.
//!
//! Logs are written to stderr; the single-line JSON summary goes to stdout so
//! the binary composes cleanly with scripts.

#![forbid(unsafe_code)]

use clap::Parser;
use market_gateway::{run_cli, Cli};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_owned());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    match run_cli(cli).await {
        Ok(summary) => match serde_json::to_string(&summary) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("failed to serialize summary: {error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            eprintln!("market-gateway error: {error}");
            std::process::exit(1);
        }
    }
}
