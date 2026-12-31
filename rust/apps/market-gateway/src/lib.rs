//! `market-gateway` library: CLI + run loops for the public market-data gateway.
//!
//! Scope is strictly **public market data**: no API keys, no request signing,
//! no order endpoints. Logs go to stderr; the machine-readable summary is
//! printed to stdout as a single JSON line.

#![forbid(unsafe_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use quant_binance::{BinanceMarketData, BinanceUsdmConfig};
use quant_events::{ConnectionStateEvent, MarketEvent};
use quant_gateway::{
    bounded_event_queue, EventPublisher, EventSubscriber, GatewayError, QueueMetrics,
};
use quant_hyperliquid::{HyperliquidConfig, HyperliquidMarketData};
use serde::Serialize;

/// Error type for the CLI layer.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid CLI arguments: {0}")]
    Args(String),
    #[error("task join error: {0}")]
    Join(String),
}

/// Venue selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Venue {
    BinanceUsdm,
    Hyperliquid,
}

impl Venue {
    /// Stable identifier used in JSON summaries and logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::BinanceUsdm => "binance_usdm",
            Self::Hyperliquid => "hyperliquid",
        }
    }

    /// Default symbol list when `--symbols` is omitted.
    #[must_use]
    pub const fn default_symbols(self) -> &'static str {
        match self {
            Self::BinanceUsdm => "BTCUSDT",
            Self::Hyperliquid => "BTC",
        }
    }
}

/// Public market-data gateway CLI.
#[derive(Debug, Parser)]
#[command(
    name = "market-gateway",
    about = "Public market-data gateway (Binance USD-M / Hyperliquid). No credentials, no trading."
)]
pub struct Cli {
    /// Venue to connect to (or to replay fixtures for).
    #[arg(long, value_enum)]
    pub venue: Venue,

    /// Comma-separated exchange-native symbols (default depends on venue).
    #[arg(long)]
    pub symbols: Option<String>,

    /// Replay recorded fixtures from this directory instead of connecting.
    #[arg(long)]
    pub fixture_dir: Option<std::path::PathBuf>,

    /// Stop after N seconds (0 = run until Ctrl-C).
    #[arg(long, default_value_t = 0)]
    pub duration_secs: u64,

    /// Bounded event queue capacity.
    #[arg(long, default_value_t = 4096)]
    pub queue_capacity: usize,
}

/// Parse a comma-separated symbol list, rejecting empty or duplicate entries.
pub fn parse_symbols(raw: &str) -> Result<Vec<String>, AppError> {
    let mut symbols = Vec::new();
    for part in raw.split(',') {
        let symbol = part.trim();
        if symbol.is_empty() {
            return Err(AppError::Args(
                "symbols must not contain empty entries".into(),
            ));
        }
        if symbols.iter().any(|existing: &String| existing == symbol) {
            return Err(AppError::Args(format!("duplicate symbol: {symbol}")));
        }
        symbols.push(symbol.to_owned());
    }
    if symbols.is_empty() {
        return Err(AppError::Args("at least one symbol is required".into()));
    }
    Ok(symbols)
}

/// Event counters collected by the consumer side of the queue.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EventSummary {
    pub total: u64,
    pub order_book_snapshots: u64,
    pub order_book_deltas: u64,
    pub trade_ticks: u64,
    pub funding_events: u64,
    pub candles: u64,
    pub connection_state_events: u64,
    pub gap_events: u64,
}

impl EventSummary {
    /// Count one event by variant.
    pub fn record(&mut self, event: &MarketEvent) {
        self.total += 1;
        match event {
            MarketEvent::OrderBookSnapshot(_) => self.order_book_snapshots += 1,
            MarketEvent::OrderBookDelta(_) => self.order_book_deltas += 1,
            MarketEvent::TradeTick(_) => self.trade_ticks += 1,
            MarketEvent::FundingEvent(_) => self.funding_events += 1,
            MarketEvent::Candle(_) => self.candles += 1,
            MarketEvent::ConnectionState(_) => self.connection_state_events += 1,
            MarketEvent::Gap(_) => self.gap_events += 1,
        }
    }
}

/// Queue statistics snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueueSummary {
    pub capacity: usize,
    pub published: u64,
    pub dropped: u64,
    pub high_water: usize,
}

impl From<&QueueMetrics> for QueueSummary {
    fn from(metrics: &QueueMetrics) -> Self {
        Self {
            capacity: metrics.capacity(),
            published: metrics.published(),
            dropped: metrics.dropped(),
            high_water: metrics.high_water(),
        }
    }
}

/// Machine-readable run summary printed to stdout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppSummary {
    pub venue: &'static str,
    pub mode: &'static str,
    pub events: EventSummary,
    pub queue: QueueSummary,
    pub elapsed_ms: u64,
}

/// Consume events until all publishers are dropped.
pub fn spawn_consumer(mut subscriber: EventSubscriber) -> tokio::task::JoinHandle<EventSummary> {
    tokio::spawn(async move {
        let mut summary = EventSummary::default();
        while let Some(event) = subscriber.recv().await {
            summary.record(&event);
        }
        summary
    })
}

async fn finish(
    venue: Venue,
    mode: &'static str,
    publisher: EventPublisher,
    consumer: tokio::task::JoinHandle<EventSummary>,
    started: Instant,
) -> Result<AppSummary, AppError> {
    let metrics = publisher.metrics().clone();
    drop(publisher);
    let events = consumer
        .await
        .map_err(|error| AppError::Join(error.to_string()))?;
    Ok(AppSummary {
        venue: venue.name(),
        mode,
        events,
        queue: QueueSummary::from(&metrics),
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Replay recorded fixtures for `venue` through a bounded queue without network I/O.
pub async fn run_replay(
    venue: Venue,
    fixture_dir: &Path,
    queue_capacity: usize,
) -> Result<AppSummary, AppError> {
    let started = Instant::now();
    let (publisher, subscriber) = bounded_event_queue(queue_capacity)?;
    let consumer = spawn_consumer(subscriber);
    // The replay helper publishes synchronously through the same bounded queue.
    // Both adapters return their own `ReplayStats`; the CLI summary only needs
    // the counted events, so discard adapter-specific stats here.
    let publish_result = match venue {
        Venue::BinanceUsdm => {
            BinanceMarketData::replay_fixture_dir(fixture_dir, &publisher).map(|_| ())
        }
        Venue::Hyperliquid => {
            HyperliquidMarketData::replay_fixture_dir(fixture_dir, &publisher).map(|_| ())
        }
    };
    if let Err(error) = publish_result {
        // Dropping the publisher ends the consumer; surface the original error.
        drop(publisher);
        let _ = consumer.await;
        return Err(AppError::Gateway(error));
    }
    finish(venue, "fixture_replay", publisher, consumer, started).await
}

fn spawn_shutdown(duration_secs: u64) -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        if duration_secs == 0 {
            let _ = tokio::signal::ctrl_c().await;
        } else {
            tokio::time::sleep(Duration::from_secs(duration_secs)).await;
        }
        let _ = tx.send(true);
    });
    rx
}

/// Run the Binance USD-M public market-data gateway until shutdown.
pub async fn run_live_binance(
    config: BinanceUsdmConfig,
    queue_capacity: usize,
    duration_secs: u64,
) -> Result<AppSummary, AppError> {
    let started = Instant::now();
    let venue = Venue::BinanceUsdm;
    let (publisher, subscriber) = bounded_event_queue(queue_capacity)?;
    let consumer = spawn_consumer(subscriber);
    let shutdown = spawn_shutdown(duration_secs);
    let gateway = BinanceMarketData::new(config)?;
    let stats = gateway.run(publisher.clone(), shutdown).await;
    let summary = finish(venue, "live", publisher, consumer, started).await?;
    match stats {
        Ok(stats) => {
            tracing::info!(?stats, "binance gateway stopped");
            Ok(summary)
        }
        Err(error) => Err(AppError::Gateway(error)),
    }
}

/// Run the Hyperliquid public market-data gateway until shutdown.
pub async fn run_live_hyperliquid(
    config: HyperliquidConfig,
    queue_capacity: usize,
    duration_secs: u64,
) -> Result<AppSummary, AppError> {
    let started = Instant::now();
    let venue = Venue::Hyperliquid;
    let (publisher, subscriber) = bounded_event_queue(queue_capacity)?;
    let consumer = spawn_consumer(subscriber);
    let shutdown = spawn_shutdown(duration_secs);
    let gateway = HyperliquidMarketData::new(config)?;
    let stats = gateway.run(publisher.clone(), shutdown).await;
    let summary = finish(venue, "live", publisher, consumer, started).await?;
    match stats {
        Ok(stats) => {
            tracing::info!(?stats, "hyperliquid gateway stopped");
            Ok(summary)
        }
        Err(error) => Err(AppError::Gateway(error)),
    }
}

/// Execute the parsed CLI.
pub async fn run_cli(cli: Cli) -> Result<AppSummary, AppError> {
    if cli.queue_capacity == 0 {
        return Err(AppError::Args(
            "--queue-capacity must be greater than zero".into(),
        ));
    }
    if let Some(dir) = &cli.fixture_dir {
        return run_replay(cli.venue, dir, cli.queue_capacity).await;
    }
    let raw_symbols = cli
        .symbols
        .clone()
        .unwrap_or_else(|| cli.venue.default_symbols().to_owned());
    let symbols = parse_symbols(&raw_symbols)?;
    match cli.venue {
        Venue::BinanceUsdm => {
            let mut config = BinanceUsdmConfig {
                symbols,
                ..BinanceUsdmConfig::default()
            };
            // Keep the venue-specific rate-limit defaults (2400 weight/min for
            // Binance) and only override the queue capacity from the CLI.
            config.gateway.queue = quant_gateway::QueueConfig {
                capacity: cli.queue_capacity,
            };
            config.validate()?;
            run_live_binance(config, cli.queue_capacity, cli.duration_secs).await
        }
        Venue::Hyperliquid => {
            let mut config = HyperliquidConfig {
                coins: symbols,
                ..HyperliquidConfig::default()
            };
            // Keep Hyperliquid's 1200 weight/min default instead of replacing
            // the whole `GatewayConfig` with the generic Binance-oriented one.
            config.gateway.queue = quant_gateway::QueueConfig {
                capacity: cli.queue_capacity,
            };
            config.validate()?;
            run_live_hyperliquid(config, cli.queue_capacity, cli.duration_secs).await
        }
    }
}

/// Extract connection-state transitions for lightweight assertions in tests.
#[must_use]
pub fn connection_state_of(event: &MarketEvent) -> Option<&ConnectionStateEvent> {
    match event {
        MarketEvent::ConnectionState(state) => Some(state),
        _ => None,
    }
}
