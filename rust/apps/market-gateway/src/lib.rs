//! `market-gateway` library: CLI + run loops for the public market-data gateway.
//!
//! Scope is strictly **public market data**: no API keys, no request signing,
//! no order endpoints. Logs go to stderr; the machine-readable summary is
//! printed to stdout as a single JSON line.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use quant_binance::{BinanceMarketData, BinanceUsdmConfig};
use quant_events::{ConnectionStateEvent, MarketEvent};
use quant_gateway::{
    bounded_event_queue, EventPublisher, EventSubscriber, GatewayError, QueueMetrics,
};
use quant_hyperliquid::{HyperliquidConfig, HyperliquidMarketData};
use serde::Serialize;

mod ipc;

pub use ipc::{
    wait_for_ready_file, IpcOutput, IpcSettings, IpcSummary, IpcTransportArg, RingDrainSummary,
    RingDrainer,
};

/// Error type for the CLI layer.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Ipc(#[from] quant_ipc::IpcError),
    #[error("invalid CLI arguments: {0}")]
    Args(String),
    #[error("task join error: {0}")]
    Join(String),
    #[error("timed out after {0:?} waiting for the IPC ready file")]
    ReadyTimeout(Duration),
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

    /// Additionally publish parsed events to a quant-ipc transport.
    ///
    /// When omitted, no IPC transport is opened and the summary has no `ipc`
    /// field. `ring` is fully in-process (an internal drainer receives the
    /// events); `shm` and `uds` deliver to an external consumer.
    #[arg(long, value_enum)]
    pub ipc_transport: Option<IpcTransportArg>,

    /// IPC endpoint: shared-memory service name (`shm`) or socket path (`uds`).
    ///
    /// Required for `shm` and `uds`; ignored for `ring`.
    #[arg(long)]
    pub ipc_endpoint: Option<String>,

    /// Bounded queue capacity of the IPC transport.
    #[arg(long, default_value_t = 1024)]
    pub ipc_capacity: usize,

    /// Maximum encoded IPC frame payload in bytes.
    #[arg(long, default_value_t = quant_ipc::DEFAULT_MAX_FRAME_BYTES)]
    pub ipc_max_frame_bytes: usize,

    /// Wait until this path exists before opening the IPC transport.
    #[arg(long)]
    pub ipc_ready_file: Option<PathBuf>,

    /// Maximum seconds to wait for `--ipc-ready-file`.
    #[arg(long, default_value_t = 10)]
    pub ipc_ready_timeout_secs: u64,

    /// Maximum seconds to wait for buffered IPC frames to flush on shutdown.
    #[arg(long, default_value_t = 5)]
    pub ipc_flush_timeout_secs: u64,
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
    pub open_interest_events: u64,
    pub liquidation_events: u64,
    pub instrument_metadata_events: u64,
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
            MarketEvent::OpenInterest(_) => self.open_interest_events += 1,
            MarketEvent::Liquidation(_) => self.liquidation_events += 1,
            MarketEvent::InstrumentMetadata(_) => self.instrument_metadata_events += 1,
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
    /// IPC output counters; omitted when `--ipc-transport` was not used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipc: Option<IpcSummary>,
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

/// Consume events until all publishers are dropped, forwarding each event to
/// the optional IPC output, then flush and summarize the IPC side.
///
/// Errors from the IPC transport never abort the local drain: drops and
/// failures are counted in [`IpcSummary`] and logged to stderr.
pub fn spawn_consumer_with_ipc(
    mut subscriber: EventSubscriber,
    mut ipc: Option<IpcOutput>,
    flush_timeout: Duration,
) -> tokio::task::JoinHandle<(EventSummary, Option<IpcSummary>)> {
    tokio::spawn(async move {
        let mut summary = EventSummary::default();
        while let Some(event) = subscriber.recv().await {
            summary.record(&event);
            if let Some(output) = ipc.as_mut() {
                if let Err(error) = output.publish_event(&event) {
                    // `publish_event` already counted and logged the failure.
                    tracing::debug!(%error, "ipc publish failed; local drain continues");
                }
            }
        }
        // `finish_summary` flushes and snapshots counters; the publisher is
        // dropped when this task returns, which closes the transport.
        let ipc_summary = ipc
            .as_mut()
            .map(|output| output.finish_summary(flush_timeout));
        (summary, ipc_summary)
    })
}

/// Construct the optional IPC output for a run.
fn open_ipc(
    settings: Option<&IpcSettings>,
) -> Result<(Option<IpcOutput>, Option<RingDrainer>), AppError> {
    match settings {
        Some(settings) => {
            let (output, drainer) = IpcOutput::from_settings(settings)?;
            Ok((Some(output), drainer))
        }
        None => Ok((None, None)),
    }
}

fn flush_timeout_of(settings: Option<&IpcSettings>) -> Duration {
    settings.map_or(Duration::ZERO, |settings| settings.flush_timeout)
}

/// Stop the local queue consumer and collect the final summaries.
async fn finish(
    venue: Venue,
    mode: &'static str,
    publisher: EventPublisher,
    consumer: tokio::task::JoinHandle<(EventSummary, Option<IpcSummary>)>,
    ring_drainer: Option<RingDrainer>,
    started: Instant,
) -> Result<AppSummary, AppError> {
    let metrics = publisher.metrics().clone();
    drop(publisher);
    let (events, mut ipc) = consumer
        .await
        .map_err(|error| AppError::Join(error.to_string()))?;
    // The consumer task owned the IPC publisher and dropped it on return, so
    // the ring drainer observes `Closed` and exits; fold its counters in.
    if let (Some(drainer), Some(summary)) = (ring_drainer, ipc.as_mut()) {
        let drained = drainer.join();
        summary.received = Some(drained.received);
        summary.missing_events = Some(drained.missing_events);
        summary.transport_gaps = Some(drained.transport_gaps);
        summary.decode_errors = Some(drained.decode_errors);
        summary.closed = summary.closed || drained.closed;
        tracing::info!(
            received = drained.received,
            missing_events = drained.missing_events,
            transport_gaps = drained.transport_gaps,
            closed = drained.closed,
            "ring ipc drainer finished"
        );
    }
    Ok(AppSummary {
        venue: venue.name(),
        mode,
        events,
        queue: QueueSummary::from(&metrics),
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        ipc,
    })
}

/// Replay recorded fixtures for `venue` through a bounded queue without network I/O.
pub async fn run_replay(
    venue: Venue,
    fixture_dir: &Path,
    queue_capacity: usize,
) -> Result<AppSummary, AppError> {
    run_replay_with_ipc(venue, fixture_dir, queue_capacity, None).await
}

/// Like [`run_replay`], optionally publishing every parsed event to a `quant-ipc` transport.
///
/// If IPC construction fails (invalid configuration, missing endpoint, shm
/// service mismatch, UDS connect timeout, ...), the error is returned before
/// any fixture is read. `IpcSettings::ready_file` is only awaited by
/// [`run_cli`]; library callers must ensure the consumer side exists first.
pub async fn run_replay_with_ipc(
    venue: Venue,
    fixture_dir: &Path,
    queue_capacity: usize,
    ipc: Option<IpcSettings>,
) -> Result<AppSummary, AppError> {
    let started = Instant::now();
    let (publisher, subscriber) = bounded_event_queue(queue_capacity)?;
    let (ipc_output, ring_drainer) = open_ipc(ipc.as_ref())?;
    let consumer = spawn_consumer_with_ipc(subscriber, ipc_output, flush_timeout_of(ipc.as_ref()));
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
        // Dropping the publisher ends the consumer (and closes the IPC
        // transport); surface the original error.
        drop(publisher);
        let _ = consumer.await;
        if let Some(drainer) = ring_drainer {
            let _ = drainer.join();
        }
        return Err(AppError::Gateway(error));
    }
    finish(
        venue,
        "fixture_replay",
        publisher,
        consumer,
        ring_drainer,
        started,
    )
    .await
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
    run_live_binance_with_ipc(config, queue_capacity, duration_secs, None).await
}

/// Like [`run_live_binance`], optionally publishing every parsed event to a `quant-ipc` transport.
pub async fn run_live_binance_with_ipc(
    config: BinanceUsdmConfig,
    queue_capacity: usize,
    duration_secs: u64,
    ipc: Option<IpcSettings>,
) -> Result<AppSummary, AppError> {
    let started = Instant::now();
    let venue = Venue::BinanceUsdm;
    let (publisher, subscriber) = bounded_event_queue(queue_capacity)?;
    let (ipc_output, ring_drainer) = open_ipc(ipc.as_ref())?;
    let consumer = spawn_consumer_with_ipc(subscriber, ipc_output, flush_timeout_of(ipc.as_ref()));
    let shutdown = spawn_shutdown(duration_secs);
    let gateway = BinanceMarketData::new(config)?;
    let stats = gateway.run(publisher.clone(), shutdown).await;
    let summary = finish(venue, "live", publisher, consumer, ring_drainer, started).await?;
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
    run_live_hyperliquid_with_ipc(config, queue_capacity, duration_secs, None).await
}

/// Like [`run_live_hyperliquid`], optionally publishing every parsed event to a `quant-ipc` transport.
pub async fn run_live_hyperliquid_with_ipc(
    config: HyperliquidConfig,
    queue_capacity: usize,
    duration_secs: u64,
    ipc: Option<IpcSettings>,
) -> Result<AppSummary, AppError> {
    let started = Instant::now();
    let venue = Venue::Hyperliquid;
    let (publisher, subscriber) = bounded_event_queue(queue_capacity)?;
    let (ipc_output, ring_drainer) = open_ipc(ipc.as_ref())?;
    let consumer = spawn_consumer_with_ipc(subscriber, ipc_output, flush_timeout_of(ipc.as_ref()));
    let shutdown = spawn_shutdown(duration_secs);
    let gateway = HyperliquidMarketData::new(config)?;
    let stats = gateway.run(publisher.clone(), shutdown).await;
    let summary = finish(venue, "live", publisher, consumer, ring_drainer, started).await?;
    match stats {
        Ok(stats) => {
            tracing::info!(?stats, "hyperliquid gateway stopped");
            Ok(summary)
        }
        Err(error) => Err(AppError::Gateway(error)),
    }
}

/// Build IPC settings from CLI flags; `None` when `--ipc-transport` is absent.
fn build_ipc_settings(cli: &Cli) -> Result<Option<IpcSettings>, AppError> {
    let Some(transport) = cli.ipc_transport else {
        if cli.ipc_endpoint.is_some() || cli.ipc_ready_file.is_some() {
            tracing::warn!("--ipc-endpoint / --ipc-ready-file are ignored without --ipc-transport");
        }
        return Ok(None);
    };
    let settings = IpcSettings {
        transport,
        endpoint: cli.ipc_endpoint.clone(),
        capacity: cli.ipc_capacity,
        max_frame_bytes: cli.ipc_max_frame_bytes,
        ready_file: cli.ipc_ready_file.clone(),
        ready_timeout: Duration::from_secs(cli.ipc_ready_timeout_secs),
        flush_timeout: Duration::from_secs(cli.ipc_flush_timeout_secs),
    };
    settings.validate()?;
    Ok(Some(settings))
}

/// Execute the parsed CLI.
pub async fn run_cli(cli: Cli) -> Result<AppSummary, AppError> {
    if cli.queue_capacity == 0 {
        return Err(AppError::Args(
            "--queue-capacity must be greater than zero".into(),
        ));
    }
    if cli.ipc_capacity == 0 {
        return Err(AppError::Args(
            "--ipc-capacity must be greater than zero".into(),
        ));
    }
    let ipc = build_ipc_settings(&cli)?;
    if let Some(settings) = &ipc {
        if let Some(path) = &settings.ready_file {
            wait_for_ready_file(path, settings.ready_timeout).await?;
        }
    }
    if let Some(dir) = &cli.fixture_dir {
        return run_replay_with_ipc(cli.venue, dir, cli.queue_capacity, ipc).await;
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
            run_live_binance_with_ipc(config, cli.queue_capacity, cli.duration_secs, ipc).await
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
            run_live_hyperliquid_with_ipc(config, cli.queue_capacity, cli.duration_secs, ipc).await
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
