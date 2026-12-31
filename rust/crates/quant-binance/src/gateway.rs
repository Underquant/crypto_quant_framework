//! Binance USD-M public market-data gateway: WebSocket loop, snapshot recovery,
//! heartbeat supervision, reconnect backoff and deterministic fixture replay.
//!
//! # WebSocket routing (verified 2026-12-31, `docs/p2/EXCHANGE_API_VERIFICATION.md`)
//!
//! `fstream.binance.com` requires routed paths: `<symbol>@depth...` belongs to
//! `/public` while `<symbol>@aggTrade` and `<symbol>@markPrice@1s` belong to
//! `/market`; an unrouted `/stream` connection only receives Public data. The
//! gateway therefore opens:
//!
//! - one **public** connection: [`BinanceUsdmConfig::public_stream_url`]
//!   (`{ws_url}/public/stream?streams=btcusdt@depth@100ms/...`) which owns the
//!   depth stream, the [`DepthSynchronizer`]s and REST snapshot requests;
//! - one **market** connection (when `include_trades` or `include_mark_price`):
//!   [`BinanceUsdmConfig::market_stream_url`]
//!   (`{ws_url}/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s`).
//!
//! Official USD-M streams do not include `<symbol>@trade`; live trade events
//! come from `@aggTrade`. The parser still understands `trade` payloads because
//! recorded fixtures contain them.
//!
//! # Event output
//!
//! - synced book: `OrderBookSnapshot` (the REST baseline, sequence =
//!   `lastUpdateId`) followed by each accepted `OrderBookDelta` in order;
//! - depth gap / queue drop while publishing a delta: `Gap` (when a sequence
//!   gap was detected) and a fresh REST snapshot after `resnapshot_cooldown_ms`;
//! - `trade`/`aggTrade`: `TradeTick` (`m == true` ⇒ `TickSide::Sell`);
//! - `markPriceUpdate`: `FundingEvent { is_settled: false, .. }`;
//! - connection transitions: `ConnectionState` (`Connected`, `Disconnected`,
//!   `Reconnecting`, `Degraded`, `Stale`).
//!
//! Publishing is non-blocking through [`EventPublisher::try_publish`]; queue
//! overflow increments `queue_drops` and — for order-book events — forces a
//! resynchronisation because downstream missed data. The reader never blocks
//! waiting for queue space.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use quant_core::{InstrumentId, TimestampNs};
use quant_events::{ConnectionState, MarketEvent};
use quant_gateway::{
    ConnectionMonitor, EventPublisher, ExponentialBackoff, GatewayConfig, GatewayError,
    PublishError, Result,
};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::messages::{
    depth_snapshot_from_rest, depth_to_delta, funding_event_from_mark_price, parse_ws_message,
    trade_to_tick, BinanceWsMessage, MessageContext,
};
use crate::rest::BinanceRestClient;
use crate::symbols::SymbolIndex;
use crate::sync::{DepthSynchronizer, SyncEvent, SyncState};

/// Default public REST base URL.
pub const DEFAULT_REST_BASE_URL: &str = "https://fapi.binance.com";
/// Default WebSocket base URL (routed paths are appended per connection).
pub const DEFAULT_WS_URL: &str = "wss://fstream.binance.com";
/// Default diff-depth speed suffix.
pub const DEFAULT_DEPTH_SPEED: &str = "100ms";
/// Default depth stream speed, kept next to [`DEFAULT_DEPTH_SPEED`].
pub const DEPTH_LIMIT_FOR_SNAPSHOT: u32 = 1_000;

const SHUTDOWN_REASON: &str = "shutdown";
const ALLOWED_DEPTH_SPEEDS: [&str; 3] = ["100ms", "250ms", "500ms"];

/// Gateway configuration for Binance USD-M public market data.
#[derive(Clone, Debug)]
pub struct BinanceUsdmConfig {
    /// REST base URL (`https://fapi.binance.com` by default).
    pub rest_base_url: String,
    /// WebSocket base URL without routed path (`wss://fstream.binance.com`).
    ///
    /// Routed paths (`/public/stream?streams=...` and `/market/stream?streams=...`)
    /// are appended automatically unless an explicit override is set below.
    pub ws_url: String,
    /// Optional full public-route URL override (tests / custom proxies).
    ///
    /// When `None`, the URL is derived from `ws_url` as
    /// `{ws_url}/public/stream?streams=<symbol>@depth@<speed>/...`.
    pub ws_public_url: Option<String>,
    /// Optional full market-route URL override (tests / custom proxies).
    ///
    /// When `None`, the URL is derived from `ws_url` as
    /// `{ws_url}/market/stream?streams=<symbol>@aggTrade/<symbol>@markPrice@1s/...`.
    pub ws_market_url: Option<String>,
    /// Exchange-native symbols to subscribe (e.g. `["BTCUSDT"]`).
    pub symbols: Vec<String>,
    /// Shared queue/reconnect/heartbeat/rate-limit configuration.
    pub gateway: GatewayConfig,
    /// Diff-depth speed: `"100ms"`, `"250ms"` or `"500ms"`.
    pub depth_speed: String,
    /// Subscribe `<symbol>@aggTrade` on the market connection (trade ticks).
    pub include_trades: bool,
    /// Subscribe `<symbol>@markPrice@1s` on the market connection (funding events).
    pub include_mark_price: bool,
}

impl Default for BinanceUsdmConfig {
    fn default() -> Self {
        Self {
            rest_base_url: DEFAULT_REST_BASE_URL.to_owned(),
            ws_url: DEFAULT_WS_URL.to_owned(),
            ws_public_url: None,
            ws_market_url: None,
            symbols: vec!["BTCUSDT".to_owned()],
            gateway: GatewayConfig::default(),
            depth_speed: DEFAULT_DEPTH_SPEED.to_owned(),
            include_trades: true,
            include_mark_price: true,
        }
    }
}

impl BinanceUsdmConfig {
    /// Validate URLs, symbols, depth speed and the embedded [`GatewayConfig`].
    pub fn validate(&self) -> Result<()> {
        if self.symbols.is_empty() {
            return Err(GatewayError::Config(
                "symbols must contain at least one symbol".into(),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for symbol in &self.symbols {
            if symbol.is_empty() || !symbol.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(GatewayError::Config(format!(
                    "invalid symbol {symbol:?}: expected non-empty ASCII alphanumeric"
                )));
            }
            if !seen.insert(symbol.to_ascii_uppercase()) {
                return Err(GatewayError::Config(format!(
                    "duplicate symbol {symbol:?} in config"
                )));
            }
        }
        validate_url(
            &self.rest_base_url,
            &["https://", "http://"],
            "rest_base_url",
        )?;
        validate_url(&self.ws_url, &["wss://", "ws://"], "ws_url")?;
        if self.ws_url.contains('?') || self.ws_url.contains('#') {
            return Err(GatewayError::Config(
                "ws_url must be a base URL without query string or fragment; routed paths are appended".into(),
            ));
        }
        if let Some(url) = &self.ws_public_url {
            validate_url(url, &["wss://", "ws://"], "ws_public_url")?;
        }
        if let Some(url) = &self.ws_market_url {
            validate_url(url, &["wss://", "ws://"], "ws_market_url")?;
        }
        if !ALLOWED_DEPTH_SPEEDS.contains(&self.depth_speed.as_str()) {
            return Err(GatewayError::Config(format!(
                "invalid depth_speed {:?}; allowed values are {:?}",
                self.depth_speed, ALLOWED_DEPTH_SPEEDS
            )));
        }
        self.gateway.validate()?;
        Ok(())
    }

    /// Primary (public route) WebSocket URL: depth streams only.
    ///
    /// Example: `wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms`.
    /// `combined_stream_url` is kept as an alias of this method; market streams
    /// are served on a separate connection, see [`Self::market_stream_url`].
    #[must_use]
    pub fn combined_stream_url(&self) -> String {
        self.public_stream_url()
    }

    /// Public-route URL for `<symbol>@depth@<speed>` streams.
    ///
    /// Returns `ws_public_url` verbatim when configured, otherwise
    /// `{ws_url}/public/stream?streams=<symbol>@depth@<speed>/...`.
    #[must_use]
    pub fn public_stream_url(&self) -> String {
        if let Some(url) = &self.ws_public_url {
            return url.clone();
        }
        let streams: Vec<String> = self
            .symbols
            .iter()
            .map(|symbol| format!("{}@depth@{}", symbol.to_ascii_lowercase(), self.depth_speed))
            .collect();
        format!(
            "{}/public/stream?streams={}",
            self.ws_url.trim_end_matches('/'),
            streams.join("/")
        )
    }

    /// Market-route URL for `<symbol>@aggTrade` / `<symbol>@markPrice@1s`
    /// streams, or `None` when neither trades nor mark price are enabled.
    ///
    /// Returns `ws_market_url` verbatim when configured, otherwise
    /// `{ws_url}/market/stream?streams=...`.
    #[must_use]
    pub fn market_stream_url(&self) -> Option<String> {
        if !self.include_trades && !self.include_mark_price {
            return None;
        }
        if let Some(url) = &self.ws_market_url {
            return Some(url.clone());
        }
        let mut streams = Vec::with_capacity(self.symbols.len() * 2);
        for symbol in &self.symbols {
            let lower = symbol.to_ascii_lowercase();
            if self.include_trades {
                streams.push(format!("{lower}@aggTrade"));
            }
            if self.include_mark_price {
                streams.push(format!("{lower}@markPrice@1s"));
            }
        }
        Some(format!(
            "{}/market/stream?streams={}",
            self.ws_url.trim_end_matches('/'),
            streams.join("/")
        ))
    }
}

/// Running counters returned by [`BinanceMarketData::run`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GatewayStats {
    /// WebSocket connections established (public + market connections).
    pub connects: u64,
    /// Established connections that ended (including the final shutdown).
    pub disconnects: u64,
    /// REST snapshots that synchronised a book.
    pub snapshots: u64,
    /// Deltas applied to a synced book.
    pub deltas_applied: u64,
    /// Trade ticks published.
    pub trades: u64,
    /// Sequence gaps detected (a `Gap` event was produced).
    pub gaps: u64,
    /// Resynchronisations requested (gap, stale snapshot, queue drop, overflow).
    pub resyncs: u64,
    /// Events rejected by the bounded queue.
    pub queue_drops: u64,
    /// Events accepted by the bounded queue (all kinds).
    pub events_published: u64,
    /// Funding events published from `markPriceUpdate`.
    pub funding_events: u64,
    /// Frames or REST payloads rejected as malformed/invalid.
    pub protocol_errors: u64,
}

impl GatewayStats {
    fn merge(&mut self, other: &Self) {
        self.connects += other.connects;
        self.disconnects += other.disconnects;
        self.snapshots += other.snapshots;
        self.deltas_applied += other.deltas_applied;
        self.trades += other.trades;
        self.gaps += other.gaps;
        self.resyncs += other.resyncs;
        self.queue_drops += other.queue_drops;
        self.events_published += other.events_published;
        self.funding_events += other.funding_events;
        self.protocol_errors += other.protocol_errors;
    }
}

/// Counters returned by [`BinanceMarketData::replay_fixture_dir`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayStats {
    /// Total market events published to the queue (all kinds).
    pub events: usize,
    /// `OrderBookSnapshot` events published.
    pub snapshots: usize,
    /// `OrderBookDelta` events published.
    pub deltas: usize,
    /// `TradeTick` events published.
    pub trades: usize,
    /// `Gap` events published.
    pub gaps: usize,
    /// `FundingEvent` events published.
    pub funding: usize,
    /// `bookTicker` frames decoded (no `MarketEvent` mapping).
    pub book_tickers: usize,
    /// Times the synchroniser required a new snapshot (gap/overflow/stale).
    pub resyncs: usize,
    /// Events rejected by the bounded queue.
    pub queue_drops: usize,
    /// Fixture frames that could not be decoded.
    pub protocol_errors: usize,
}

/// Binance USD-M public market-data gateway.
#[derive(Clone, Debug)]
pub struct BinanceMarketData {
    config: BinanceUsdmConfig,
}

impl BinanceMarketData {
    /// Validate `config` and create a gateway handle (no I/O yet).
    pub fn new(config: BinanceUsdmConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Validated configuration.
    #[must_use]
    pub fn config(&self) -> &BinanceUsdmConfig {
        &self.config
    }

    /// Run until `shutdown` becomes `true` (or the channel closes), or until
    /// the reconnect retry budget is exhausted. Returns the collected counters.
    ///
    /// `publisher` is used for non-blocking [`EventPublisher::try_publish`]
    /// calls; full queues never stall the reader.
    pub async fn run(
        &self,
        publisher: EventPublisher,
        shutdown: watch::Receiver<bool>,
    ) -> Result<GatewayStats> {
        let mut shutdown = shutdown;
        let mut stats = GatewayStats::default();
        let mut rest = BinanceRestClient::new(&self.config.rest_base_url, &self.config.gateway)?;
        let Some(index) = load_symbol_index(&mut rest, &self.config, &mut shutdown).await? else {
            return Ok(stats);
        };
        let templates = resolve_symbols(&self.config, &index)?;
        let mut public_stats = GatewayStats::default();
        let mut market_stats = GatewayStats::default();

        let outcome = if let Some(market_url) = self.config.market_stream_url() {
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let stop_from_run = stop_tx.clone();
            let mut external = shutdown.clone();
            let forwarder = tokio::spawn(async move {
                wait_for_shutdown(&mut external).await;
                let _ = stop_tx.send(true);
            });
            let market_config = self.config.clone();
            let market_publisher = publisher.clone();
            let market_templates = templates.clone();
            let market_task = tokio::spawn(async move {
                let mut stats = GatewayStats::default();
                let result = run_market_loop(
                    &market_config,
                    &market_url,
                    &market_templates,
                    &market_publisher,
                    &mut stop_rx,
                    &mut stats,
                )
                .await;
                (result, stats)
            });

            let public_result = run_public_loop(
                &self.config,
                &publisher,
                &templates,
                rest,
                &mut shutdown,
                &mut public_stats,
            )
            .await;
            let _ = stop_from_run.send(true);
            let (market_result, collected) = match market_task.await {
                Ok((result, stats)) => (result, stats),
                Err(error) => (
                    Err(GatewayError::Transport(format!(
                        "market stream task failed: {error}"
                    ))),
                    GatewayStats::default(),
                ),
            };
            forwarder.abort();
            market_stats = collected;
            public_result.and(market_result)
        } else {
            run_public_loop(
                &self.config,
                &publisher,
                &templates,
                rest,
                &mut shutdown,
                &mut public_stats,
            )
            .await
        };
        outcome?;

        stats.merge(&public_stats);
        stats.merge(&market_stats);
        Ok(stats)
    }

    /// Deterministically replay a recorded fixture directory
    /// (`fixtures/p2/binance_usdm`) into `publisher`.
    ///
    /// Reads `rest_exchange_info.json`, any `rest_depth_<SYMBOL>.json` snapshots
    /// and `ws_stream.jsonl` (lines `{"recv_ts_ns": ..., "msg": <frame>}` or a
    /// bare frame). Recorded `recv_ts_ns` values become the receive/processing
    /// timestamps so replay is reproducible. The recorded REST snapshot is
    /// delivered as soon as the first depth delta is buffered; if it is older
    /// than the buffered stream the synchroniser reports `ResyncRequired` and
    /// (having no fresher REST source offline) the depth stream for that symbol
    /// stays unsynchronised. A missing or stale recorded snapshot is therefore
    /// surfaced in the logs and in `resyncs`, never hidden.
    pub fn replay_fixture_dir(dir: &Path, publisher: &EventPublisher) -> Result<ReplayStats> {
        let mut stats = ReplayStats::default();

        let exchange_path = dir.join("rest_exchange_info.json");
        let exchange_text = read_text(&exchange_path)?;
        let exchange_json: Value = serde_json::from_str(&exchange_text).map_err(|error| {
            GatewayError::Protocol(format!(
                "invalid JSON in {}: {error}",
                exchange_path.display()
            ))
        })?;
        let index = SymbolIndex::from_exchange_info(&exchange_json)?;

        // Collect recorded REST depth snapshots keyed by native symbol.
        let mut snapshots: BTreeMap<String, Value> = BTreeMap::new();
        let entries = std::fs::read_dir(dir).map_err(|error| {
            GatewayError::transport(format!("cannot read {}: {error}", dir.display()))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| GatewayError::transport(error.to_string()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix("rest_depth_") else {
                continue;
            };
            let Some(symbol) = rest.strip_suffix(".json") else {
                continue;
            };
            let text = read_text(&entry.path())?;
            let value: Value = serde_json::from_str(&text).map_err(|error| {
                GatewayError::Protocol(format!(
                    "invalid JSON in {}: {error}",
                    entry.path().display()
                ))
            })?;
            snapshots.insert(symbol.to_ascii_uppercase(), value);
        }

        let ws_path = dir.join("ws_stream.jsonl");
        let ws_text = read_text(&ws_path)?;

        let mut symbols: HashMap<String, ReplaySymbol> = HashMap::new();
        let mut first_recv_ns: Option<i128> = None;

        for (line_index, raw_line) in ws_text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let line_no = line_index + 1;
            let record: Value = match serde_json::from_str(line) {
                Ok(value) => value,
                Err(error) => {
                    stats.protocol_errors += 1;
                    warn!(line = line_no, %error, "skipping unparseable fixture line");
                    continue;
                }
            };
            // Recorder wrapper `{"recv_ts_ns": ..., "msg": <frame>}`; otherwise the
            // line itself is the frame (combined envelope or raw payload).
            let frame = record.get("msg").unwrap_or(&record);
            let recv_ns = record
                .get("recv_ts_ns")
                .and_then(Value::as_i64)
                .filter(|ns| *ns > 0);
            let baseline = *first_recv_ns.get_or_insert_with(|| i128::from(recv_ns.unwrap_or(0)));
            let ctx = match recv_ns {
                Some(ns) => {
                    let receive = TimestampNs::from_epoch_ns(i128::from(ns));
                    let offset = i128::from(ns) - baseline;
                    MessageContext {
                        receive_ts_ns: receive,
                        processing_ts_ns: receive,
                        monotonic_ns: u128::try_from(offset).unwrap_or(0),
                    }
                }
                None => {
                    stats.protocol_errors += 1;
                    warn!(
                        line = line_no,
                        "fixture line has no positive `recv_ts_ns`; skipping"
                    );
                    continue;
                }
            };

            let message = match parse_ws_message(&frame.to_string()) {
                Ok(message) => message,
                Err(error) => {
                    stats.protocol_errors += 1;
                    warn!(line = line_no, %error, "skipping undecodable fixture frame");
                    continue;
                }
            };

            match message {
                BinanceWsMessage::Depth(event) => {
                    let Some(instrument) = index.instrument(&event.symbol) else {
                        warn!(symbol = %event.symbol, line = line_no, "fixture depth symbol not in exchangeInfo");
                        continue;
                    };
                    let replay_symbol = symbols.entry(event.symbol.clone()).or_insert_with(|| {
                        ReplaySymbol::new(instrument.clone(), snapshots.get(&event.symbol).cloned())
                    });
                    let delta = match depth_to_delta(&event, &replay_symbol.instrument, &ctx) {
                        Ok(delta) => delta,
                        Err(error) => {
                            stats.protocol_errors += 1;
                            warn!(line = line_no, %error, "invalid fixture depth update");
                            continue;
                        }
                    };
                    match replay_symbol.sync.on_delta(delta) {
                        Ok(SyncEvent::Buffered) => {
                            if !replay_symbol.snapshot_attempted {
                                replay_symbol.snapshot_attempted = true;
                                deliver_replay_snapshot(replay_symbol, &ctx, publisher, &mut stats);
                            }
                        }
                        Ok(SyncEvent::Applied(delta)) => {
                            if replay_publish(
                                publisher,
                                MarketEvent::OrderBookDelta(delta),
                                &mut stats,
                            ) {
                                stats.deltas += 1;
                            }
                        }
                        Ok(SyncEvent::Stale) => {}
                        Ok(SyncEvent::Gap(gap)) => {
                            stats.resyncs += 1;
                            if replay_publish(publisher, MarketEvent::Gap(gap), &mut stats) {
                                stats.gaps += 1;
                            }
                        }
                        Ok(SyncEvent::ResyncRequired { reason }) => {
                            stats.resyncs += 1;
                            warn!(symbol = %event.symbol, %reason, "fixture replay requires a fresh snapshot that is not available offline");
                        }
                        Ok(SyncEvent::Synced { .. }) => {}
                        Err(error) => {
                            stats.protocol_errors += 1;
                            warn!(line = line_no, %error, "fixture delta rejected by synchroniser");
                        }
                    }
                }
                BinanceWsMessage::Trade(payload) => {
                    let Some(instrument) = index.instrument(&payload.symbol) else {
                        warn!(symbol = %payload.symbol, line = line_no, "fixture trade symbol not in exchangeInfo");
                        continue;
                    };
                    match trade_to_tick(&payload, instrument, &ctx) {
                        Ok(tick) => {
                            if replay_publish(publisher, MarketEvent::TradeTick(tick), &mut stats) {
                                stats.trades += 1;
                            }
                        }
                        Err(error) => {
                            stats.protocol_errors += 1;
                            warn!(line = line_no, %error, "invalid fixture trade payload");
                        }
                    }
                }
                BinanceWsMessage::MarkPrice(payload) => {
                    let Some(instrument) = index.instrument(&payload.symbol) else {
                        warn!(symbol = %payload.symbol, line = line_no, "fixture mark-price symbol not in exchangeInfo");
                        continue;
                    };
                    match funding_event_from_mark_price(&payload, instrument, &ctx) {
                        Ok(event) => {
                            if replay_publish(
                                publisher,
                                MarketEvent::FundingEvent(event),
                                &mut stats,
                            ) {
                                stats.funding += 1;
                            }
                        }
                        Err(error) => {
                            stats.protocol_errors += 1;
                            warn!(line = line_no, %error, "invalid fixture mark-price payload");
                        }
                    }
                }
                BinanceWsMessage::BookTicker(_) => {
                    stats.book_tickers += 1;
                }
                BinanceWsMessage::Other { event_type } => {
                    debug!(%event_type, line = line_no, "ignoring fixture event type");
                }
            }
        }

        if stats.queue_drops > 0 {
            // A dropped book event would leave downstream with positions that
            // silently diverge from the recorded stream; fail the replay instead
            // of returning partial-success counters.
            return Err(GatewayError::Desync(format!(
                "fixture replay event queue overflow: {} events dropped; replay aborted",
                stats.queue_drops
            )));
        }
        info!(
            events = stats.events,
            snapshots = stats.snapshots,
            deltas = stats.deltas,
            trades = stats.trades,
            gaps = stats.gaps,
            "fixture replay complete"
        );
        Ok(stats)
    }
}

struct ReplaySymbol {
    instrument: InstrumentId,
    sync: DepthSynchronizer,
    snapshot: Option<Value>,
    snapshot_attempted: bool,
}

impl ReplaySymbol {
    fn new(instrument: InstrumentId, snapshot: Option<Value>) -> Self {
        let sync = DepthSynchronizer::new(instrument.clone(), 8_192);
        Self {
            instrument,
            sync,
            snapshot,
            snapshot_attempted: false,
        }
    }
}

fn deliver_replay_snapshot(
    symbol: &mut ReplaySymbol,
    ctx: &MessageContext,
    publisher: &EventPublisher,
    stats: &mut ReplayStats,
) {
    let Some(snapshot_json) = symbol.snapshot.clone() else {
        stats.resyncs += 1;
        warn!(
            symbol = %symbol.instrument.native_symbol,
            "no recorded REST depth snapshot for symbol; depth stream cannot synchronise offline"
        );
        return;
    };
    let snapshot = match depth_snapshot_from_rest(&snapshot_json, &symbol.instrument, ctx) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            stats.protocol_errors += 1;
            warn!(symbol = %symbol.instrument.native_symbol, %error, "invalid recorded REST depth snapshot");
            return;
        }
    };
    match symbol.sync.on_snapshot(snapshot) {
        Ok(SyncEvent::Synced {
            snapshot,
            applied,
            dropped_buffered,
        }) => {
            let sequence = snapshot.sequence;
            if replay_publish(publisher, MarketEvent::OrderBookSnapshot(snapshot), stats) {
                stats.snapshots += 1;
            }
            let applied_len = applied.len();
            for delta in applied {
                if replay_publish(publisher, MarketEvent::OrderBookDelta(delta), stats) {
                    stats.deltas += 1;
                }
            }
            info!(
                symbol = %symbol.instrument.native_symbol,
                snapshot_sequence = ?sequence,
                applied = applied_len,
                dropped_buffered,
                "replayed snapshot synchronised recorded order book"
            );
        }
        Ok(SyncEvent::Gap(gap)) => {
            stats.resyncs += 1;
            if replay_publish(publisher, MarketEvent::Gap(gap), stats) {
                stats.gaps += 1;
            }
        }
        Ok(SyncEvent::ResyncRequired { reason }) => {
            stats.resyncs += 1;
            warn!(symbol = %symbol.instrument.native_symbol, %reason, "recorded snapshot cannot seed the recorded stream");
        }
        Ok(other) => {
            stats.resyncs += 1;
            warn!(symbol = %symbol.instrument.native_symbol, event = ?other, "unexpected snapshot outcome during replay");
        }
        Err(error) => {
            stats.protocol_errors += 1;
            warn!(symbol = %symbol.instrument.native_symbol, %error, "recorded snapshot rejected by synchroniser");
        }
    }
}

fn replay_publish(publisher: &EventPublisher, event: MarketEvent, stats: &mut ReplayStats) -> bool {
    if let Err(error) = event.validate() {
        stats.protocol_errors += 1;
        warn!(%error, "dropping invalid replay event");
        return false;
    }
    match publisher.try_publish(event) {
        Ok(()) => {
            stats.events += 1;
            true
        }
        Err(PublishError::Full) => {
            stats.queue_drops += 1;
            warn!("event queue full during replay; event dropped");
            false
        }
        Err(PublishError::Closed) => {
            stats.queue_drops += 1;
            warn!("event queue closed during replay; event dropped");
            false
        }
    }
}

fn read_text(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|error| {
        GatewayError::transport(format!("cannot read {}: {error}", path.display()))
    })
}

fn validate_url(url: &str, schemes: &[&str], label: &str) -> Result<()> {
    let trimmed = url.trim();
    let matched = schemes.iter().any(|scheme| {
        trimmed
            .strip_prefix(scheme)
            .is_some_and(|rest| !rest.is_empty())
    });
    if !matched || trimmed.chars().any(char::is_whitespace) {
        return Err(GatewayError::Config(format!(
            "invalid {label} {url:?}: expected one of {schemes:?} followed by a host"
        )));
    }
    Ok(())
}

fn resolve_symbols(
    config: &BinanceUsdmConfig,
    index: &SymbolIndex,
) -> Result<Vec<(String, InstrumentId)>> {
    let mut resolved = Vec::with_capacity(config.symbols.len());
    for raw in &config.symbols {
        let native = raw.to_ascii_uppercase();
        let instrument = index.instrument(&native).cloned().ok_or_else(|| {
            GatewayError::Config(format!(
                "symbol {native} is not a TRADING PERPETUAL contract in exchangeInfo"
            ))
        })?;
        resolved.push((native, instrument));
    }
    Ok(resolved)
}

async fn load_symbol_index(
    rest: &mut BinanceRestClient,
    config: &BinanceUsdmConfig,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<SymbolIndex>> {
    let mut backoff = ExponentialBackoff::new(config.gateway.reconnect);
    loop {
        if *shutdown.borrow() {
            return Ok(None);
        }
        match rest.exchange_info().await {
            Ok(json) => return SymbolIndex::from_exchange_info(&json).map(Some),
            Err(GatewayError::RateLimited { retry_after_ms }) => {
                let Some(backoff_delay) = backoff.next_delay() else {
                    return Err(GatewayError::RateLimited { retry_after_ms });
                };
                // Respect Retry-After as a floor and still consume the retry budget
                // so repeated 429s cannot spin in a tight loop.
                let delay = backoff_delay.max(Duration::from_millis(retry_after_ms.max(1)));
                warn!(
                    retry_after_ms,
                    attempt = backoff.attempt(),
                    delay_ms = delay.as_millis() as u64,
                    "exchangeInfo rate limited; waiting before retry"
                );
                if sleep_or_shutdown(delay, shutdown).await {
                    return Ok(None);
                }
            }
            Err(error) => {
                let Some(delay) = backoff.next_delay() else {
                    return Err(error);
                };
                warn!(%error, attempt = backoff.attempt(), "exchangeInfo request failed; retrying");
                if sleep_or_shutdown(delay, shutdown).await {
                    return Ok(None);
                }
            }
        }
    }
}

/// Per-connection state for one symbol.
struct SymbolRuntime {
    native: String,
    instrument: InstrumentId,
    sync: DepthSynchronizer,
    snapshot_requested: bool,
    next_attempt_at: Option<Instant>,
    last_request_at: Option<Instant>,
    rest_backoff: ExponentialBackoff,
}

impl SymbolRuntime {
    fn new(native: String, instrument: InstrumentId, config: &BinanceUsdmConfig) -> Self {
        let mut rest_backoff = ExponentialBackoff::new(config.gateway.reconnect);
        rest_backoff.reset();
        Self {
            sync: DepthSynchronizer::new(instrument.clone(), config.gateway.max_buffered_deltas),
            native,
            instrument,
            snapshot_requested: false,
            next_attempt_at: None,
            last_request_at: None,
            rest_backoff,
        }
    }
}

fn build_lookup(symbols: &[SymbolRuntime]) -> HashMap<String, usize> {
    let mut lookup = HashMap::with_capacity(symbols.len() * 2);
    for (index, symbol) in symbols.iter().enumerate() {
        lookup.insert(symbol.native.to_ascii_uppercase(), index);
        lookup.insert(symbol.native.to_ascii_lowercase(), index);
    }
    lookup
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublishOutcome {
    Published,
    Dropped,
}

fn publish_event(
    publisher: &EventPublisher,
    event: MarketEvent,
    stats: &mut GatewayStats,
) -> PublishOutcome {
    if let Err(error) = event.validate() {
        stats.protocol_errors += 1;
        warn!(%error, "dropping invalid market event before publish");
        return PublishOutcome::Dropped;
    }
    match publisher.try_publish(event) {
        Ok(()) => {
            stats.events_published += 1;
            PublishOutcome::Published
        }
        Err(PublishError::Full) => {
            stats.queue_drops += 1;
            warn!(
                capacity = publisher.metrics().capacity(),
                dropped = publisher.metrics().dropped(),
                "event queue full; market event dropped"
            );
            PublishOutcome::Dropped
        }
        Err(PublishError::Closed) => {
            stats.queue_drops += 1;
            warn!("event queue closed; market event dropped");
            PublishOutcome::Dropped
        }
    }
}

fn emit_connection_state(
    publisher: &EventPublisher,
    stats: &mut GatewayStats,
    state: ConnectionState,
    reason: Option<String>,
) {
    match ConnectionMonitor::event(None, state, reason) {
        Ok(event) => {
            let _ = publish_event(publisher, MarketEvent::ConnectionState(event), stats);
        }
        Err(error) => warn!(%error, ?state, "failed to build connection-state event"),
    }
}

fn websocket_config(
    config: &quant_gateway::GatewayConfig,
) -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(config.max_message_bytes))
        .max_frame_size(Some(config.max_message_bytes))
}

fn heartbeat_tick(config: &quant_gateway::HeartbeatConfig) -> Duration {
    let quarter = (config.stale_after_ms / 4).max(10);
    Duration::from_millis(config.ping_interval_ms.min(quarter).max(1))
}

/// Resolve `std::future::pending` when there is no due snapshot.
async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Sleep for `delay`, returning `true` if shutdown interrupted the sleep.
async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => *shutdown.borrow(),
        _ = wait_for_shutdown(shutdown) => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackoffOutcome {
    Elapsed,
    Shutdown,
    Exhausted,
}

async fn wait_backoff(
    backoff: &mut ExponentialBackoff,
    shutdown: &mut watch::Receiver<bool>,
) -> BackoffOutcome {
    let Some(delay) = backoff.next_delay() else {
        return BackoffOutcome::Exhausted;
    };
    tokio::select! {
        _ = tokio::time::sleep(delay) => {
            if *shutdown.borrow() { BackoffOutcome::Shutdown } else { BackoffOutcome::Elapsed }
        }
        _ = wait_for_shutdown(shutdown) => BackoffOutcome::Shutdown,
    }
}

fn ensure_snapshot_requested(
    runtime: &mut SymbolRuntime,
    now: Instant,
    config: &BinanceUsdmConfig,
) {
    if runtime.snapshot_requested {
        return;
    }
    runtime.snapshot_requested = true;
    let cooldown = Duration::from_millis(config.gateway.resnapshot_cooldown_ms);
    let earliest = match runtime.last_request_at {
        Some(last) => (last + cooldown).max(now),
        None => now,
    };
    runtime.next_attempt_at = Some(earliest);
}

fn schedule_after_cooldown(runtime: &mut SymbolRuntime, now: Instant, config: &BinanceUsdmConfig) {
    runtime.snapshot_requested = true;
    let cooldown = Duration::from_millis(config.gateway.resnapshot_cooldown_ms.max(1));
    runtime.next_attempt_at = Some(now + cooldown);
}

fn schedule_after_rest_failure(runtime: &mut SymbolRuntime, now: Instant) {
    match runtime.rest_backoff.next_delay() {
        Some(delay) => {
            runtime.snapshot_requested = true;
            runtime.next_attempt_at = Some(now + delay);
        }
        None => {
            runtime.snapshot_requested = false;
            runtime.next_attempt_at = None;
            warn!(
                symbol = %runtime.native,
                "depth snapshot retry budget exhausted; waiting for the next depth event"
            );
        }
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsFrame = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>;

enum ReadStep {
    Shutdown,
    SnapshotDue,
    Heartbeat,
    Frame(std::result::Result<Option<WsFrame>, tokio::time::error::Elapsed>),
}

async fn run_public_loop(
    config: &BinanceUsdmConfig,
    publisher: &EventPublisher,
    templates: &[(String, InstrumentId)],
    mut rest: BinanceRestClient,
    shutdown: &mut watch::Receiver<bool>,
    stats: &mut GatewayStats,
) -> Result<()> {
    if *shutdown.borrow() {
        return Ok(());
    }
    let url = config.public_stream_url();
    let mut backoff = ExponentialBackoff::new(config.gateway.reconnect);
    let mut monitor = ConnectionMonitor::new(config.gateway.heartbeat);
    let connect_timeout = Duration::from_millis(config.gateway.read_timeout_ms.max(1));

    'connection: loop {
        if *shutdown.borrow() {
            break;
        }
        let connect = tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown) => break 'connection,
            outcome = tokio::time::timeout(
                connect_timeout,
                tokio_tungstenite::connect_async_with_config(
                    &url,
                    Some(websocket_config(&config.gateway)),
                    false,
                ),
            ) => outcome,
        };
        let mut ws = match connect {
            Ok(Ok((ws, _response))) => ws,
            Ok(Err(error)) => {
                let reason = format!("connect failed: {error}");
                warn!(url = %url, %reason, attempt = backoff.attempt(), "binance public websocket connect failed");
                emit_connection_state(
                    publisher,
                    stats,
                    ConnectionState::Reconnecting,
                    Some(reason),
                );
                match wait_backoff(&mut backoff, shutdown).await {
                    BackoffOutcome::Elapsed => continue,
                    BackoffOutcome::Shutdown => break,
                    BackoffOutcome::Exhausted => {
                        warn!(
                            attempts = backoff.attempt(),
                            "binance public reconnect attempts exhausted"
                        );
                        break;
                    }
                }
            }
            Err(_elapsed) => {
                let reason = format!("connect timed out after {} ms", connect_timeout.as_millis());
                warn!(url = %url, %reason, "binance public websocket connect timed out");
                emit_connection_state(
                    publisher,
                    stats,
                    ConnectionState::Reconnecting,
                    Some(reason),
                );
                match wait_backoff(&mut backoff, shutdown).await {
                    BackoffOutcome::Elapsed => continue,
                    BackoffOutcome::Shutdown => break,
                    BackoffOutcome::Exhausted => break,
                }
            }
        };

        stats.connects += 1;
        backoff.reset();
        monitor.on_connected(Instant::now());
        emit_connection_state(publisher, stats, ConnectionState::Connected, None);
        info!(url = %url, symbols = ?config.symbols, "binance public market-data websocket connected");

        let mut session = PublicSession {
            config,
            publisher,
            stats,
            rest: &mut rest,
            shutdown,
            symbols: templates
                .iter()
                .map(|(native, instrument)| {
                    SymbolRuntime::new(native.clone(), instrument.clone(), config)
                })
                .collect(),
            lookup: HashMap::new(),
            monitor,
        };
        session.lookup = build_lookup(&session.symbols);

        let disconnect_reason = session.run(&mut ws).await;
        monitor = session.monitor;
        let now = Instant::now();
        stats.disconnects += 1;
        monitor.on_disconnected(now, disconnect_reason.clone());
        if disconnect_reason == SHUTDOWN_REASON {
            emit_connection_state(
                publisher,
                stats,
                ConnectionState::Disconnected,
                Some(SHUTDOWN_REASON.to_owned()),
            );
            break 'connection;
        }
        warn!(reason = %disconnect_reason, "binance public websocket disconnected");
        emit_connection_state(
            publisher,
            stats,
            ConnectionState::Disconnected,
            Some(disconnect_reason.clone()),
        );
        emit_connection_state(
            publisher,
            stats,
            ConnectionState::Reconnecting,
            Some(disconnect_reason),
        );
        match wait_backoff(&mut backoff, shutdown).await {
            BackoffOutcome::Elapsed => {}
            BackoffOutcome::Shutdown => break 'connection,
            BackoffOutcome::Exhausted => {
                warn!(
                    attempts = backoff.attempt(),
                    "binance public reconnect attempts exhausted"
                );
                break 'connection;
            }
        }
    }
    Ok(())
}

struct PublicSession<'a> {
    config: &'a BinanceUsdmConfig,
    publisher: &'a EventPublisher,
    stats: &'a mut GatewayStats,
    rest: &'a mut BinanceRestClient,
    shutdown: &'a mut watch::Receiver<bool>,
    symbols: Vec<SymbolRuntime>,
    lookup: HashMap<String, usize>,
    monitor: ConnectionMonitor,
}

impl PublicSession<'_> {
    async fn run(&mut self, ws: &mut WsStream) -> String {
        let tick = heartbeat_tick(&self.config.gateway.heartbeat);
        let mut heartbeat = tokio::time::interval(tick);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let read_timeout = Duration::from_millis(self.config.gateway.read_timeout_ms.max(1));

        loop {
            if *self.shutdown.borrow() {
                return SHUTDOWN_REASON.to_owned();
            }
            let next_due = self
                .symbols
                .iter()
                .filter_map(|symbol| symbol.next_attempt_at)
                .min();
            // A due snapshot must not wait for the timer wheel to advance: issue
            // it before polling the socket so timing is independent of read speed.
            if next_due.is_some_and(|at| at <= Instant::now()) {
                self.process_due_snapshots().await;
                continue;
            }
            let step = tokio::select! {
                biased;
                _ = wait_for_shutdown(self.shutdown) => ReadStep::Shutdown,
                _ = sleep_until_opt(next_due) => ReadStep::SnapshotDue,
                _ = heartbeat.tick() => ReadStep::Heartbeat,
                result = tokio::time::timeout(read_timeout, ws.next()) => ReadStep::Frame(result),
            };
            match step {
                ReadStep::Shutdown => return SHUTDOWN_REASON.to_owned(),
                ReadStep::SnapshotDue => self.process_due_snapshots().await,
                ReadStep::Heartbeat => {
                    let now = Instant::now();
                    if let Some(state) = self.monitor.evaluate(now) {
                        let reason = self.monitor.last_reason().map(str::to_owned);
                        emit_connection_state(self.publisher, self.stats, state, reason);
                    }
                    if let Some(error) = self.monitor.heartbeat_error(now) {
                        return format!("heartbeat timeout: {error}");
                    }
                }
                ReadStep::Frame(frame) => match frame {
                    // Read timeout is only a wake-up; silence is judged by the
                    // heartbeat branch against `stale_after_ms`.
                    Err(_elapsed) => {}
                    Ok(None) => return "websocket stream ended".to_owned(),
                    Ok(Some(Err(error))) => return format!("websocket error: {error}"),
                    Ok(Some(Ok(message))) => {
                        let now = Instant::now();
                        match message {
                            Message::Text(text) => {
                                self.note_message(now);
                                self.handle_text(text.as_str());
                            }
                            Message::Binary(bytes) => {
                                self.note_message(now);
                                match std::str::from_utf8(&bytes) {
                                    Ok(text) => self.handle_text(text),
                                    Err(_) => {
                                        self.stats.protocol_errors += 1;
                                        warn!("ignoring non-UTF-8 binary websocket frame");
                                    }
                                }
                            }
                            Message::Ping(payload) => {
                                self.note_message(now);
                                if let Err(error) = ws.send(Message::Pong(payload)).await {
                                    return format!("websocket pong send failed: {error}");
                                }
                            }
                            Message::Pong(_) => {
                                self.note_message(now);
                                self.monitor.on_pong(now);
                            }
                            Message::Close(_) => return "websocket closed by peer".to_owned(),
                            Message::Frame(_) => {}
                        }
                    }
                },
            }
        }
    }

    fn note_message(&mut self, now: Instant) {
        if let Some(recovered) = self.monitor.on_message(now) {
            emit_connection_state(self.publisher, self.stats, recovered, None);
        }
    }

    fn handle_text(&mut self, text: &str) {
        if text.len() > self.config.gateway.max_message_bytes {
            self.stats.protocol_errors += 1;
            warn!(
                bytes = text.len(),
                limit = self.config.gateway.max_message_bytes,
                "ignoring oversized websocket frame"
            );
            return;
        }
        let ctx = match MessageContext::capture() {
            Ok(ctx) => ctx,
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(%error, "failed to capture local timestamps");
                return;
            }
        };
        let message = match parse_ws_message(text) {
            Ok(message) => message,
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(%error, "failed to parse binance websocket frame");
                return;
            }
        };
        match message {
            BinanceWsMessage::Depth(event) => self.handle_depth(&event, &ctx),
            BinanceWsMessage::Trade(payload) => {
                if self.config.include_trades {
                    self.handle_trade(&payload, &ctx);
                }
            }
            BinanceWsMessage::MarkPrice(payload) => {
                if self.config.include_mark_price {
                    self.handle_mark_price(&payload, &ctx);
                }
            }
            BinanceWsMessage::BookTicker(event) => {
                debug!(symbol = %event.symbol, "ignoring bookTicker on the public connection (L2 comes from depth)");
            }
            BinanceWsMessage::Other { event_type } => {
                debug!(%event_type, "ignoring unsupported binance event type");
            }
        }
    }

    fn handle_depth(&mut self, event: &crate::messages::DepthUpdateEvent, ctx: &MessageContext) {
        let Some(&index) = self.lookup.get(&event.symbol) else {
            debug!(symbol = %event.symbol, "ignoring depth update for unsubscribed symbol");
            return;
        };
        let delta = match depth_to_delta(event, &self.symbols[index].instrument, ctx) {
            Ok(delta) => delta,
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(symbol = %event.symbol, %error, "invalid depth update payload");
                return;
            }
        };
        let now = Instant::now();
        let outcome = self.symbols[index].sync.on_delta(delta);
        let runtime = &mut self.symbols[index];
        match outcome {
            Ok(SyncEvent::Buffered) => {
                if runtime.sync.state() != SyncState::Synced {
                    ensure_snapshot_requested(runtime, now, self.config);
                }
            }
            Ok(SyncEvent::Applied(delta)) => {
                self.stats.deltas_applied += 1;
                if publish_event(
                    self.publisher,
                    MarketEvent::OrderBookDelta(delta),
                    self.stats,
                ) == PublishOutcome::Dropped
                {
                    // Downstream missed this delta: rebuild the book and resnapshot.
                    runtime
                        .sync
                        .mark_resync("event queue full while publishing order book delta");
                    self.stats.resyncs += 1;
                    ensure_snapshot_requested(runtime, now, self.config);
                }
            }
            Ok(SyncEvent::Stale) => {
                debug!(symbol = %runtime.native, "ignored stale depth delta");
            }
            Ok(SyncEvent::Gap(gap)) => {
                self.stats.gaps += 1;
                self.stats.resyncs += 1;
                warn!(
                    symbol = %runtime.native,
                    expected = gap.expected_sequence,
                    received = gap.received_sequence,
                    missing = gap.missing_count,
                    "order book sequence gap; a fresh snapshot is required"
                );
                let _ = publish_event(self.publisher, MarketEvent::Gap(gap), self.stats);
                ensure_snapshot_requested(runtime, now, self.config);
            }
            Ok(SyncEvent::ResyncRequired { reason }) => {
                self.stats.resyncs += 1;
                warn!(symbol = %runtime.native, %reason, "depth synchroniser requires a fresh snapshot");
                ensure_snapshot_requested(runtime, now, self.config);
            }
            Ok(SyncEvent::Synced { .. }) => {}
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(symbol = %runtime.native, %error, "depth delta rejected by synchroniser");
            }
        }
    }

    fn handle_trade(&mut self, payload: &crate::messages::TradePayload, ctx: &MessageContext) {
        let Some(&index) = self.lookup.get(&payload.symbol) else {
            debug!(symbol = %payload.symbol, "ignoring trade for unsubscribed symbol");
            return;
        };
        let instrument = self.symbols[index].instrument.clone();
        match trade_to_tick(payload, &instrument, ctx) {
            Ok(tick) => {
                if publish_event(self.publisher, MarketEvent::TradeTick(tick), self.stats)
                    == PublishOutcome::Published
                {
                    self.stats.trades += 1;
                }
            }
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(symbol = %payload.symbol, %error, "invalid trade payload");
            }
        }
    }

    fn handle_mark_price(
        &mut self,
        payload: &crate::messages::MarkPriceEvent,
        ctx: &MessageContext,
    ) {
        let Some(&index) = self.lookup.get(&payload.symbol) else {
            debug!(symbol = %payload.symbol, "ignoring mark price for unsubscribed symbol");
            return;
        };
        let instrument = self.symbols[index].instrument.clone();
        match funding_event_from_mark_price(payload, &instrument, ctx) {
            Ok(event) => {
                if publish_event(self.publisher, MarketEvent::FundingEvent(event), self.stats)
                    == PublishOutcome::Published
                {
                    self.stats.funding_events += 1;
                }
            }
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(symbol = %payload.symbol, %error, "invalid mark price payload");
            }
        }
    }

    async fn process_due_snapshots(&mut self) {
        for index in 0..self.symbols.len() {
            let now = Instant::now();
            let due = {
                let runtime = &self.symbols[index];
                runtime.snapshot_requested && runtime.next_attempt_at.is_some_and(|at| at <= now)
            };
            if !due {
                continue;
            }
            self.symbols[index].last_request_at = Some(now);
            self.symbols[index].next_attempt_at = None;
            let native = self.symbols[index].native.clone();
            let response = self.rest.depth(&native, DEPTH_LIMIT_FOR_SNAPSHOT).await;
            let runtime = &mut self.symbols[index];
            match response {
                Ok(json) => {
                    let snapshot = match MessageContext::capture() {
                        Ok(ctx) => depth_snapshot_from_rest(&json, &runtime.instrument, &ctx),
                        Err(error) => Err(error),
                    };
                    match snapshot {
                        Ok(snapshot) => match runtime.sync.on_snapshot(snapshot) {
                            Ok(SyncEvent::Synced {
                                snapshot,
                                applied,
                                dropped_buffered,
                            }) => {
                                runtime.snapshot_requested = false;
                                runtime.next_attempt_at = None;
                                runtime.rest_backoff.reset();
                                self.stats.snapshots += 1;
                                let sequence = snapshot.sequence;
                                let snapshot_published = publish_event(
                                    self.publisher,
                                    MarketEvent::OrderBookSnapshot(snapshot),
                                    self.stats,
                                ) == PublishOutcome::Published;
                                if !snapshot_published {
                                    runtime.sync.mark_resync(
                                        "event queue full while publishing order book snapshot",
                                    );
                                    self.stats.resyncs += 1;
                                    schedule_after_cooldown(runtime, Instant::now(), self.config);
                                    continue;
                                }
                                let applied_len = applied.len();
                                let mut replay_dropped = false;
                                for delta in applied {
                                    self.stats.deltas_applied += 1;
                                    if publish_event(
                                        self.publisher,
                                        MarketEvent::OrderBookDelta(delta),
                                        self.stats,
                                    ) == PublishOutcome::Dropped
                                    {
                                        replay_dropped = true;
                                        break;
                                    }
                                }
                                if replay_dropped {
                                    runtime.sync.mark_resync(
                                        "event queue full while publishing buffered deltas",
                                    );
                                    self.stats.resyncs += 1;
                                    schedule_after_cooldown(runtime, Instant::now(), self.config);
                                } else {
                                    info!(
                                        symbol = %runtime.native,
                                        snapshot_sequence = ?sequence,
                                        applied = applied_len,
                                        dropped_buffered,
                                        "binance order book synchronised"
                                    );
                                }
                            }
                            Ok(SyncEvent::Gap(gap)) => {
                                self.stats.gaps += 1;
                                self.stats.resyncs += 1;
                                warn!(
                                    symbol = %runtime.native,
                                    expected = gap.expected_sequence,
                                    received = gap.received_sequence,
                                    "sequence gap while replaying buffered deltas after snapshot"
                                );
                                let _ = publish_event(
                                    self.publisher,
                                    MarketEvent::Gap(gap),
                                    self.stats,
                                );
                                schedule_after_cooldown(runtime, Instant::now(), self.config);
                            }
                            Ok(SyncEvent::ResyncRequired { reason }) => {
                                self.stats.resyncs += 1;
                                warn!(symbol = %runtime.native, %reason, "snapshot rejected; scheduling a fresh snapshot");
                                schedule_after_cooldown(runtime, Instant::now(), self.config);
                            }
                            Ok(other) => {
                                self.stats.resyncs += 1;
                                warn!(symbol = %runtime.native, event = ?other, "unexpected snapshot outcome");
                                schedule_after_cooldown(runtime, Instant::now(), self.config);
                            }
                            Err(error) => {
                                self.stats.protocol_errors += 1;
                                warn!(symbol = %runtime.native, %error, "snapshot failed validation");
                                schedule_after_rest_failure(runtime, Instant::now());
                            }
                        },
                        Err(error) => {
                            self.stats.protocol_errors += 1;
                            warn!(symbol = %runtime.native, %error, "invalid REST depth snapshot payload");
                            schedule_after_rest_failure(runtime, Instant::now());
                        }
                    }
                }
                Err(GatewayError::RateLimited { retry_after_ms }) => {
                    warn!(
                        symbol = %native,
                        retry_after_ms,
                        "depth snapshot rate limited; backing off before the next attempt"
                    );
                    runtime.snapshot_requested = true;
                    runtime.next_attempt_at =
                        Some(Instant::now() + Duration::from_millis(retry_after_ms.max(1)));
                }
                Err(error) => {
                    warn!(symbol = %native, %error, "depth snapshot request failed");
                    schedule_after_rest_failure(runtime, Instant::now());
                }
            }
        }
    }
}

async fn run_market_loop(
    config: &BinanceUsdmConfig,
    url: &str,
    templates: &[(String, InstrumentId)],
    publisher: &EventPublisher,
    shutdown: &mut watch::Receiver<bool>,
    stats: &mut GatewayStats,
) -> Result<()> {
    if *shutdown.borrow() {
        return Ok(());
    }
    let mut lookup = HashMap::with_capacity(templates.len() * 2);
    for (native, instrument) in templates {
        lookup.insert(native.to_ascii_uppercase(), instrument.clone());
        lookup.insert(native.to_ascii_lowercase(), instrument.clone());
    }
    let mut backoff = ExponentialBackoff::new(config.gateway.reconnect);
    let mut monitor = ConnectionMonitor::new(config.gateway.heartbeat);
    let connect_timeout = Duration::from_millis(config.gateway.read_timeout_ms.max(1));

    'connection: loop {
        if *shutdown.borrow() {
            break;
        }
        let connect = tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown) => break 'connection,
            outcome = tokio::time::timeout(
                connect_timeout,
                tokio_tungstenite::connect_async_with_config(
                    url,
                    Some(websocket_config(&config.gateway)),
                    false,
                ),
            ) => outcome,
        };
        let mut ws = match connect {
            Ok(Ok((ws, _response))) => ws,
            Ok(Err(error)) => {
                let reason = format!("connect failed: {error}");
                warn!(url = %url, %reason, attempt = backoff.attempt(), "binance market websocket connect failed");
                emit_connection_state(
                    publisher,
                    stats,
                    ConnectionState::Reconnecting,
                    Some(reason),
                );
                match wait_backoff(&mut backoff, shutdown).await {
                    BackoffOutcome::Elapsed => continue,
                    BackoffOutcome::Shutdown | BackoffOutcome::Exhausted => break,
                }
            }
            Err(_elapsed) => {
                let reason = format!("connect timed out after {} ms", connect_timeout.as_millis());
                warn!(url = %url, %reason, "binance market websocket connect timed out");
                emit_connection_state(
                    publisher,
                    stats,
                    ConnectionState::Reconnecting,
                    Some(reason),
                );
                match wait_backoff(&mut backoff, shutdown).await {
                    BackoffOutcome::Elapsed => continue,
                    BackoffOutcome::Shutdown | BackoffOutcome::Exhausted => break,
                }
            }
        };

        stats.connects += 1;
        backoff.reset();
        monitor.on_connected(Instant::now());
        emit_connection_state(publisher, stats, ConnectionState::Connected, None);
        info!(url = %url, symbols = ?config.symbols, "binance market websocket connected");

        let mut session = MarketSession {
            config,
            publisher,
            stats,
            shutdown,
            lookup: &lookup,
            monitor,
        };
        let disconnect_reason = session.run(&mut ws).await;
        monitor = session.monitor;
        let now = Instant::now();
        stats.disconnects += 1;
        monitor.on_disconnected(now, disconnect_reason.clone());
        if disconnect_reason == SHUTDOWN_REASON {
            emit_connection_state(
                publisher,
                stats,
                ConnectionState::Disconnected,
                Some(SHUTDOWN_REASON.to_owned()),
            );
            break 'connection;
        }
        warn!(reason = %disconnect_reason, "binance market websocket disconnected");
        emit_connection_state(
            publisher,
            stats,
            ConnectionState::Disconnected,
            Some(disconnect_reason.clone()),
        );
        emit_connection_state(
            publisher,
            stats,
            ConnectionState::Reconnecting,
            Some(disconnect_reason),
        );
        match wait_backoff(&mut backoff, shutdown).await {
            BackoffOutcome::Elapsed => {}
            BackoffOutcome::Shutdown | BackoffOutcome::Exhausted => break 'connection,
        }
    }
    Ok(())
}

struct MarketSession<'a> {
    config: &'a BinanceUsdmConfig,
    publisher: &'a EventPublisher,
    stats: &'a mut GatewayStats,
    shutdown: &'a mut watch::Receiver<bool>,
    lookup: &'a HashMap<String, InstrumentId>,
    monitor: ConnectionMonitor,
}

impl MarketSession<'_> {
    async fn run(&mut self, ws: &mut WsStream) -> String {
        let tick = heartbeat_tick(&self.config.gateway.heartbeat);
        let mut heartbeat = tokio::time::interval(tick);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let read_timeout = Duration::from_millis(self.config.gateway.read_timeout_ms.max(1));

        loop {
            if *self.shutdown.borrow() {
                return SHUTDOWN_REASON.to_owned();
            }
            let step = tokio::select! {
                biased;
                _ = wait_for_shutdown(self.shutdown) => ReadStep::Shutdown,
                _ = heartbeat.tick() => ReadStep::Heartbeat,
                result = tokio::time::timeout(read_timeout, ws.next()) => ReadStep::Frame(result),
            };
            match step {
                ReadStep::Shutdown => return SHUTDOWN_REASON.to_owned(),
                ReadStep::SnapshotDue => {}
                ReadStep::Heartbeat => {
                    let now = Instant::now();
                    if let Some(state) = self.monitor.evaluate(now) {
                        let reason = self.monitor.last_reason().map(str::to_owned);
                        emit_connection_state(self.publisher, self.stats, state, reason);
                    }
                    if let Some(error) = self.monitor.heartbeat_error(now) {
                        return format!("heartbeat timeout: {error}");
                    }
                }
                ReadStep::Frame(frame) => match frame {
                    Err(_elapsed) => {}
                    Ok(None) => return "websocket stream ended".to_owned(),
                    Ok(Some(Err(error))) => return format!("websocket error: {error}"),
                    Ok(Some(Ok(message))) => {
                        let now = Instant::now();
                        match message {
                            Message::Text(text) => {
                                self.note_message(now);
                                self.handle_text(text.as_str());
                            }
                            Message::Binary(bytes) => {
                                self.note_message(now);
                                match std::str::from_utf8(&bytes) {
                                    Ok(text) => self.handle_text(text),
                                    Err(_) => {
                                        self.stats.protocol_errors += 1;
                                        warn!("ignoring non-UTF-8 binary websocket frame");
                                    }
                                }
                            }
                            Message::Ping(payload) => {
                                self.note_message(now);
                                if let Err(error) = ws.send(Message::Pong(payload)).await {
                                    return format!("websocket pong send failed: {error}");
                                }
                            }
                            Message::Pong(_) => {
                                self.note_message(now);
                                self.monitor.on_pong(now);
                            }
                            Message::Close(_) => return "websocket closed by peer".to_owned(),
                            Message::Frame(_) => {}
                        }
                    }
                },
            }
        }
    }

    fn note_message(&mut self, now: Instant) {
        if let Some(recovered) = self.monitor.on_message(now) {
            emit_connection_state(self.publisher, self.stats, recovered, None);
        }
    }

    fn handle_text(&mut self, text: &str) {
        if text.len() > self.config.gateway.max_message_bytes {
            self.stats.protocol_errors += 1;
            warn!(
                bytes = text.len(),
                limit = self.config.gateway.max_message_bytes,
                "ignoring oversized websocket frame"
            );
            return;
        }
        let ctx = match MessageContext::capture() {
            Ok(ctx) => ctx,
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(%error, "failed to capture local timestamps");
                return;
            }
        };
        let message = match parse_ws_message(text) {
            Ok(message) => message,
            Err(error) => {
                self.stats.protocol_errors += 1;
                warn!(%error, "failed to parse binance websocket frame");
                return;
            }
        };
        match message {
            BinanceWsMessage::Trade(payload) => {
                if !self.config.include_trades {
                    return;
                }
                let Some(instrument) = self.lookup.get(&payload.symbol) else {
                    debug!(symbol = %payload.symbol, "ignoring trade for unsubscribed symbol");
                    return;
                };
                match trade_to_tick(&payload, instrument, &ctx) {
                    Ok(tick) => {
                        if publish_event(self.publisher, MarketEvent::TradeTick(tick), self.stats)
                            == PublishOutcome::Published
                        {
                            self.stats.trades += 1;
                        }
                    }
                    Err(error) => {
                        self.stats.protocol_errors += 1;
                        warn!(symbol = %payload.symbol, %error, "invalid trade payload");
                    }
                }
            }
            BinanceWsMessage::MarkPrice(payload) => {
                if !self.config.include_mark_price {
                    return;
                }
                let Some(instrument) = self.lookup.get(&payload.symbol) else {
                    debug!(symbol = %payload.symbol, "ignoring mark price for unsubscribed symbol");
                    return;
                };
                match funding_event_from_mark_price(&payload, instrument, &ctx) {
                    Ok(event) => {
                        if publish_event(
                            self.publisher,
                            MarketEvent::FundingEvent(event),
                            self.stats,
                        ) == PublishOutcome::Published
                        {
                            self.stats.funding_events += 1;
                        }
                    }
                    Err(error) => {
                        self.stats.protocol_errors += 1;
                        warn!(symbol = %payload.symbol, %error, "invalid mark price payload");
                    }
                }
            }
            BinanceWsMessage::Depth(_) | BinanceWsMessage::BookTicker(_) => {
                debug!("ignoring public-route event received on the market connection");
            }
            BinanceWsMessage::Other { event_type } => {
                debug!(%event_type, "ignoring unsupported binance event type");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_gateway::{HeartbeatConfig, QueueConfig, RateLimitConfig, ReconnectConfig};

    fn test_config() -> BinanceUsdmConfig {
        BinanceUsdmConfig {
            rest_base_url: "https://fapi.binance.com".into(),
            ws_url: "wss://fstream.binance.com".into(),
            ws_public_url: None,
            ws_market_url: None,
            symbols: vec!["BTCUSDT".into(), "ETHUSDT".into()],
            gateway: GatewayConfig {
                queue: QueueConfig { capacity: 64 },
                reconnect: ReconnectConfig {
                    initial_delay_ms: 10,
                    max_delay_ms: 50,
                    multiplier: 2,
                    jitter_bps: 0,
                    max_attempts: None,
                },
                heartbeat: HeartbeatConfig {
                    ping_interval_ms: 100,
                    stale_after_ms: 300,
                    pong_timeout_ms: 100,
                },
                rest_rate_limit: RateLimitConfig::binance_usdm_default(),
                max_buffered_deltas: 16,
                resnapshot_cooldown_ms: 0,
                read_timeout_ms: 5_000,
                max_message_bytes: 64 * 1024,
            },
            depth_speed: "100ms".into(),
            include_trades: true,
            include_mark_price: true,
        }
    }

    #[test]
    fn defaults_target_public_endpoints() {
        let config = BinanceUsdmConfig::default();
        assert_eq!(config.rest_base_url, "https://fapi.binance.com");
        assert_eq!(config.ws_url, "wss://fstream.binance.com");
        assert_eq!(config.symbols, vec!["BTCUSDT".to_owned()]);
        assert_eq!(config.depth_speed, "100ms");
        assert!(config.include_trades);
        assert!(config.include_mark_price);
        config.validate().expect("default config must be valid");
    }

    #[test]
    fn builds_routed_public_and_market_urls() {
        let config = test_config();
        assert_eq!(
            config.public_stream_url(),
            "wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms/ethusdt@depth@100ms"
        );
        assert_eq!(config.combined_stream_url(), config.public_stream_url());
        assert_eq!(
            config.market_stream_url().as_deref(),
            Some(
                "wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s/ethusdt@aggTrade/ethusdt@markPrice@1s"
            )
        );

        let only_trades = BinanceUsdmConfig {
            include_mark_price: false,
            ..test_config()
        };
        assert_eq!(
            only_trades.market_stream_url().as_deref(),
            Some(
                "wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/ethusdt@aggTrade"
            )
        );
        let depth_only = BinanceUsdmConfig {
            include_trades: false,
            include_mark_price: false,
            ..test_config()
        };
        assert_eq!(depth_only.market_stream_url(), None);
        assert_eq!(
            depth_only.public_stream_url(),
            "wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms/ethusdt@depth@100ms"
        );
    }

    #[test]
    fn validates_symbols_urls_speed_and_gateway() {
        let mut config = test_config();
        assert!(config.validate().is_ok());

        config.symbols.clear();
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        let mut config = test_config();
        config.symbols = vec!["BTCUSDT".into(), "btcusdt".into()];
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        let mut config = test_config();
        config.symbols = vec!["BTC/USDT".into()];
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        let mut config = test_config();
        config.depth_speed = "50ms".into();
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        let mut config = test_config();
        config.rest_base_url = "ftp://fapi.binance.com".into();
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        let mut config = test_config();
        config.ws_url = "https://fstream.binance.com".into();
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        let mut config = test_config();
        config.ws_url = "wss://fstream.binance.com/public/stream?streams=x".into();
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        // Embedded gateway config is validated too (zero queue capacity).
        let mut config = test_config();
        config.gateway.queue.capacity = 0;
        assert!(matches!(config.validate(), Err(GatewayError::Config(_))));

        // Test-friendly http/ws URLs are accepted.
        let mut config = test_config();
        config.rest_base_url = "http://127.0.0.1:8080".into();
        config.ws_url = "ws://127.0.0.1:8081/ws".into();
        assert!(config.validate().is_ok());
        assert_eq!(
            config.public_stream_url(),
            "ws://127.0.0.1:8081/ws/public/stream?streams=btcusdt@depth@100ms/ethusdt@depth@100ms"
        );
    }

    #[test]
    fn heartbeat_tick_is_a_quarter_of_stale_or_ping_interval() {
        let defaults = HeartbeatConfig::default();
        assert_eq!(heartbeat_tick(&defaults), Duration::from_millis(7_500));
        let fast = HeartbeatConfig {
            ping_interval_ms: 100,
            stale_after_ms: 300,
            pong_timeout_ms: 100,
        };
        assert_eq!(heartbeat_tick(&fast), Duration::from_millis(75));
    }

    #[test]
    fn snapshot_scheduling_respects_cooldown_and_backoff_budget() {
        let config = test_config();
        let instrument = InstrumentId::new(
            quant_core::VenueId::new("binance").expect("venue"),
            "BTC",
            "USDT",
            quant_core::MarketType::LinearPerpetual,
            "BTCUSDT",
        )
        .expect("instrument");
        let mut runtime = SymbolRuntime::new("BTCUSDT".into(), instrument, &config);
        let now = Instant::now();
        ensure_snapshot_requested(&mut runtime, now, &config);
        assert!(runtime.snapshot_requested);
        assert_eq!(runtime.next_attempt_at, Some(now));

        // Already requested: scheduling again does not postpone the attempt.
        let later = now + Duration::from_millis(50);
        ensure_snapshot_requested(&mut runtime, later, &config);
        assert_eq!(runtime.next_attempt_at, Some(now));

        // After a request, the cooldown delays the next attempt.
        runtime.snapshot_requested = false;
        runtime.last_request_at = Some(now);
        let within_cooldown = now + Duration::from_millis(5);
        ensure_snapshot_requested(&mut runtime, within_cooldown, &config);
        // resnapshot_cooldown_ms = 0 in the test config: the attempt is due immediately.
        assert_eq!(runtime.next_attempt_at, Some(within_cooldown));

        let mut config_with_cooldown = config.clone();
        config_with_cooldown.gateway.resnapshot_cooldown_ms = 500;
        runtime.snapshot_requested = false;
        ensure_snapshot_requested(&mut runtime, within_cooldown, &config_with_cooldown);
        assert_eq!(
            runtime.next_attempt_at,
            Some(now + Duration::from_millis(500))
        );

        // Retry budget exhaustion clears the request so the next delta retriggers it.
        let mut tiny = test_config();
        tiny.gateway.reconnect.max_attempts = Some(1);
        let mut runtime = SymbolRuntime::new("BTCUSDT".into(), runtime.instrument.clone(), &tiny);
        runtime.snapshot_requested = true;
        schedule_after_rest_failure(&mut runtime, now);
        assert!(runtime.snapshot_requested);
        assert_eq!(
            runtime.next_attempt_at,
            Some(now + Duration::from_millis(10))
        );
        runtime.next_attempt_at = None;
        schedule_after_rest_failure(&mut runtime, now);
        assert!(!runtime.snapshot_requested);
        assert_eq!(runtime.next_attempt_at, None);
    }
}
