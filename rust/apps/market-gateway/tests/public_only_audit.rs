//! Static audit: the Rust public market-data crates must never contain
//! credential handling, request signing, or trading/private endpoints.

use std::fs;
use std::path::{Path, PathBuf};

/// Case-insensitive substrings that indicate credential or trading code.
const FORBIDDEN: &[&str] = &[
    "x-mbx-apikey",
    "apikey",
    "api_key",
    "privatekey",
    "private_key",
    "secret_key",
    "secretkey",
    "listenkey",
    "userdatastream",
    "/fapi/v1/order",
    "/fapi/v1/batchorders",
    "signature",
    "hmac",
    "/exchange",
];

fn rust_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("rust workspace directory")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    for entry in fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn strip_line_comment(line: &str) -> &str {
    // Remove `//` comments while leaving string contents intact enough for this
    // audit (URLs contain `//` but never a forbidden token).
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => in_string = !in_string,
            b'/' if !in_string && index + 1 < bytes.len() && bytes[index + 1] == b'/' => {
                return &line[..index];
            }
            _ => {}
        }
        index += 1;
    }
    line
}

#[test]
fn public_market_data_sources_contain_no_credentials_signing_or_private_endpoints() {
    let root = rust_dir();
    let mut files = Vec::new();
    for sub in [
        "crates/quant-gateway/src",
        "crates/quant-binance/src",
        "crates/quant-hyperliquid/src",
        "apps/market-gateway/src",
    ] {
        collect_rs_files(&root.join(sub), &mut files);
    }
    assert!(!files.is_empty(), "no source files found under {root:?}");

    let mut violations = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source");
        for (line_no, raw_line) in text.lines().enumerate() {
            let code = strip_line_comment(raw_line).to_ascii_lowercase();
            for token in FORBIDDEN {
                if code.contains(token) {
                    violations.push(format!(
                        "{}:{}: forbidden token `{token}` in: {}",
                        file.display(),
                        line_no + 1,
                        raw_line.trim()
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "public-only audit failed:\n{}",
        violations.join("\n")
    );
}

#[test]
fn public_market_data_sources_read_no_environment_credentials() {
    let root = rust_dir();
    let mut files = Vec::new();
    for sub in [
        "crates/quant-gateway/src",
        "crates/quant-binance/src",
        "crates/quant-hyperliquid/src",
        "apps/market-gateway/src",
    ] {
        collect_rs_files(&root.join(sub), &mut files);
    }
    let mut violations = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source");
        for (line_no, raw_line) in text.lines().enumerate() {
            let code = strip_line_comment(raw_line);
            if (code.contains("std::env::var") || code.contains("env::var("))
                && !code.contains("RUST_LOG")
            {
                violations.push(format!(
                    "{}:{}: unexpected env read: {}",
                    file.display(),
                    line_no + 1,
                    raw_line.trim()
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "environment credential access found:\n{}",
        violations.join("\n")
    );
}

#[test]
fn cli_parses_venue_and_rejects_bad_arguments() {
    use clap::Parser;
    use market_gateway::{parse_symbols, run_cli, Cli, Venue};

    let cli = Cli::try_parse_from([
        "market-gateway",
        "--venue",
        "binance-usdm",
        "--symbols",
        "BTCUSDT,ETHUSDT",
        "--fixture-dir",
        "/tmp/does-not-matter",
        "--queue-capacity",
        "16",
    ])
    .expect("valid CLI");
    assert_eq!(cli.venue, Venue::BinanceUsdm);
    assert_eq!(cli.queue_capacity, 16);
    assert_eq!(
        parse_symbols("BTCUSDT,ETHUSDT").expect("symbols"),
        vec!["BTCUSDT", "ETHUSDT"]
    );
    assert!(parse_symbols("BTCUSDT,,ETHUSDT").is_err());
    assert!(parse_symbols("BTCUSDT,BTCUSDT").is_err());

    let bad = Cli::try_parse_from(["market-gateway", "--venue", "unknown"]);
    assert!(bad.is_err());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let cli = Cli::try_parse_from([
        "market-gateway",
        "--venue",
        "hyperliquid",
        "--fixture-dir",
        "/tmp/does-not-matter",
        "--queue-capacity",
        "0",
    ])
    .expect("valid CLI shape");
    let result = runtime.block_on(run_cli(cli));
    assert!(result.is_err(), "zero queue capacity must be rejected");
}
