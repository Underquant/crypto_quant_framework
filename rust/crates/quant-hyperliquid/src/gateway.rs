//! Hyperliquid public WebSocket market-data gateway and offline fixture replay.
//!
//! The gateway connects to the public Hyperliquid WebSocket, subscribes to
//! `l2Book` (plus `trades` / `activeAssetCtx` when enabled) per configured
//! coin, and republishes validated [`quant_events::MarketEvent`]s. Every
//! `l2Book` frame is a complete book snapshot: it is applied to a local
//! [`L2OrderBook`] configured with [`SequencePolicy::HyperliquidSnapshotOnly`]
//! (full replacement, no delta chain, no gap events) and forwarded as an
//! [`quant_events::OrderBookSnapshot`].
//!
//! Scope is public market data only: no credentials are read and no private
//! endpoint is contacted.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use quant_core::InstrumentId;
use quant_events::{ConnectionState, MarketEvent};
use quant_gateway::{
    ConnectionMonitor, EventPublisher, ExponentialBackoff, GatewayConfig, GatewayError,
    RateLimitConfig, Result,
};
use quant_orderbook::{L2OrderBook, SequencePolicy};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::messages::{
    active_asset_ctx_to_funding, l2book_to_snapshot, parse_ws_message, parse_ws_value,
    rest_l2book_to_snapshot, trade_to_tick, unwrap_recorded_ws_line, HyperliquidWsMessage,
    MessageContext,
};
use crate::rest::{validate_endpoint, HyperliquidRestClient, DEFAULT_REST_URL};
use crate::symbols::normalize_perp_coin;

/// Official public WebSocket endpoint.
pub const DEFAULT_WS_URL: &str = "wss://api.hyperliquid.xyz/ws";

/// Exact JSON envelope required by the venue for subscriptions.
///
/// The key order (`method`, then `type` before `coin`) is fixed by formatting
/// the frame literally; coin strings are validated to contain no JSON syntax.
fn subscription_frame(subscription_type: &str, coin: &str) -> String {
    format!(
        r#"{{"method":"subscribe","subscription":{{"type":"{subscription_type}","coin":"{coin}"}}}}"#
    )
}

/// Heartbeat frame; the venue answers with `{"channel":"pong"}`.
const PING_FRAME: &str = r#"{"method":"ping"}"#;

/// Static configuration of one Hyperliquid public market-data gateway.
#[derive(Clone, Debug)]
pub struct HyperliquidConfig {
    /// Full URL of the public `/info` endpoint.
    pub rest_url: String,
    /// Full URL of the public WebSocket endpoint.
    pub ws_url: String,
    /// Perpetual coin names to subscribe, e.g. `["BTC", "ETH"]`.
    pub coins: Vec<String>,
    /// Shared gateway settings (queue-independent retry, heartbeat, limits).
    pub gateway: GatewayConfig,
    /// Subscribe to the `trades` channel in addition to `l2Book`.
    pub include_trades: bool,
    /// Subscribe to the `activeAssetCtx` channel in addition to `l2Book`.
    pub include_asset_ctx: bool,
}

impl Default for HyperliquidConfig {
    fn default() -> Self {
        Self {
            rest_url: DEFAULT_REST_URL.to_owned(),
            ws_url: DEFAULT_WS_URL.to_owned(),
            coins: vec!["BTC".to_owned()],
            gateway: GatewayConfig {
                rest_rate_limit: RateLimitConfig::hyperliquid_default(),
                ..GatewayConfig::default()
            },
            include_trades: true,
            include_asset_ctx: true,
        }
    }
}

impl HyperliquidConfig {
    /// Reject nonsensical configuration instead of silently repairing it.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError::Config`] for invalid URLs, an empty/duplicate or
    /// non-perpetual coin list, or an invalid embedded [`GatewayConfig`].
    pub fn validate(&self) -> Result<()> {
        self.gateway.validate()?;
        validate_endpoint(&self.rest_url, &["http", "https"])?;
        validate_endpoint(&self.ws_url, &["ws", "wss"])?;
        if self.coins.is_empty() {
            return Err(GatewayError::Config(
                "coins must contain at least one perpetual coin".into(),
            ));
        }
        let mut seen = HashSet::with_capacity(self.coins.len());
        for coin in &self.coins {
            normalize_perp_coin(coin).map_err(|error| {
                GatewayError::Config(format!("invalid coin in config: {error}"))
            })?;
            if !seen.insert(coin.as_str()) {
                return Err(GatewayError::Config(format!(
                    "duplicate coin {coin:?} in config"
                )));
            }
        }
        Ok(())
    }
}

/// Counters collected over one [`HyperliquidMarketData::run`] invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GatewayStats {
    /// Successful WebSocket connections (handshake + subscriptions sent).
    pub connects: u64,
    /// Established connections that ended (including shutdown).
    pub disconnects: u64,
    /// `l2Book` snapshots applied and queued for publication (including the
    /// optional REST baseline).
    pub snapshots: u64,
    /// Trades converted and queued for publication.
    pub trades: u64,
    /// `activeAssetCtx` funding updates converted and queued.
    pub funding_updates: u64,
    /// Always 0 for Hyperliquid: snapshot-only books have no sequence gaps.
    pub gaps: u64,
    /// Protocol/application errors (error channel, malformed frames,
    /// unsolicited coins, invalid payloads, undeliverable events).
    pub errors: u64,
    /// Reconnect attempts scheduled after a lost connection.
    pub reconnects: u64,
    /// Heartbeat `{"method":"ping"}` frames sent.
    pub pings_sent: u64,
    /// Events dropped because the bounded queue was full (or closed).
    pub queue_drops: u64,
    /// Events accepted by the publisher (market + connection-state events).
    pub events_published: u64,
}

/// Summary of an offline [`HyperliquidMarketData::replay_fixture_dir`] run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayStats {
    /// Events accepted by the publisher (`snapshots + trades + funding` when
    /// nothing was dropped).
    pub events: usize,
    /// Snapshots converted from REST baseline files and `l2Book` frames.
    pub snapshots: usize,
    /// Individual trades converted from `trades` frames.
    pub trades: usize,
    /// Funding events converted from `activeAssetCtx` frames.
    pub funding: usize,
    /// Error-channel frames, unknown channels, parse/conversion failures and
    /// events that could not be queued.
    pub errors: usize,
}

/// Public Hyperliquid market-data gateway.
#[derive(Debug)]
pub struct HyperliquidMarketData {
    config: HyperliquidConfig,
}

impl HyperliquidMarketData {
    /// Validate `config` and construct the gateway.
    pub fn new(config: HyperliquidConfig) -> Result<Self> {
        config.validate()?;
        // Surface REST client misconfiguration (URL, TLS/timeout builder) at startup.
        HyperliquidRestClient::new(config.rest_url.clone(), &config.gateway)?;
        Ok(Self { config })
    }

    /// Validated configuration in use.
    #[must_use]
    pub fn config(&self) -> &HyperliquidConfig {
        &self.config
    }

    /// Run until `shutdown` becomes `true` or reconnect attempts are exhausted.
    ///
    /// Flow: optional REST `l2Book` baseline per coin (failures are logged and
    /// non-fatal) -> connect WebSocket -> send subscriptions -> read loop with
    /// heartbeat supervision -> on disconnect/error reconnect with exponential
    /// backoff and resubscribe from scratch. A `ConnectionStateEvent` is
    /// published for every `Connected`, `Disconnected`, `Reconnecting`,
    /// `Degraded`/`Stale` transition, and `Disconnected` with reason
    /// `"shutdown"` when stopping.
    pub async fn run(
        &self,
        publisher: EventPublisher,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<GatewayStats> {
        let config = &self.config;
        config.validate()?;
        let mut stats = GatewayStats::default();
        if *shutdown.borrow() {
            publish_shutdown(&publisher, &mut stats);
            return Ok(stats);
        }
        let coins: Vec<(String, InstrumentId)> = config
            .coins
            .iter()
            .map(|coin| Ok((coin.clone(), normalize_perp_coin(coin)?)))
            .collect::<Result<Vec<_>>>()?;
        let mut books: HashMap<InstrumentId, L2OrderBook> = coins
            .iter()
            .map(|(_, symbol)| {
                (
                    symbol.clone(),
                    L2OrderBook::with_policy(
                        symbol.clone(),
                        SequencePolicy::HyperliquidSnapshotOnly,
                    ),
                )
            })
            .collect();

        // 1. REST baseline: one public l2Book snapshot per coin before streaming.
        //    A failure here is logged and non-fatal; WebSocket l2Book frames
        //    replace the book as soon as they arrive.
        let mut rest = HyperliquidRestClient::new(config.rest_url.clone(), &config.gateway)?;
        for (coin, symbol) in &coins {
            if *shutdown.borrow() {
                break;
            }
            match rest.l2_book(coin).await {
                Ok(payload) => match rest_l2book_to_snapshot(&payload, symbol, &MessageContext) {
                    Ok(snapshot) => match books.get_mut(symbol) {
                        Some(book) => match book.apply_snapshot(&snapshot) {
                            Ok(()) => {
                                stats.snapshots += 1;
                                info!(
                                    coin = %coin,
                                    bids = snapshot.bids.len(),
                                    asks = snapshot.asks.len(),
                                    "loaded REST l2Book baseline snapshot"
                                );
                                publish_market_event(
                                    &publisher,
                                    &mut stats,
                                    MarketEvent::OrderBookSnapshot(snapshot),
                                    Some(coin),
                                );
                            }
                            Err(error) => {
                                warn!(coin = %coin, error = %error, "failed to apply REST l2Book baseline");
                            }
                        },
                        None => {
                            warn!(coin = %coin, "no local book registered for REST baseline");
                        }
                    },
                    Err(error) => {
                        warn!(coin = %coin, error = %error, "invalid REST l2Book baseline payload");
                    }
                },
                Err(error) => {
                    warn!(
                        coin = %coin,
                        error = %error,
                        "initial REST l2Book baseline unavailable; continuing with WebSocket only"
                    );
                }
            }
        }

        // 2. Reconnecting WebSocket loop.
        let mut backoff = ExponentialBackoff::new(config.gateway.reconnect);
        {
            let mut session = Session {
                config,
                coins: &coins,
                books: &mut books,
                publisher: &publisher,
                stats: &mut stats,
                backoff: &mut backoff,
                subscription_error: None,
            };
            session.drive(&mut shutdown).await;
        }
        Ok(stats)
    }

    /// Replay `fixtures/p2/hyperliquid`-style recordings synchronously.
    ///
    /// Reads every `rest_l2book_*.json` file as a baseline snapshot, then every
    /// `ws_*.jsonl` line in order (unwrapping the recorder envelope
    /// `{"recv_ts_ns", "msg"}`) and dispatches each frame through the same
    /// parsers/converters as the live path. `error` frames and `Unknown`
    /// channels are counted in [`ReplayStats::errors`] and skipped without
    /// aborting the replay. The publisher is used non-blockingly: a full queue
    /// counts the dropped event as an error.
    pub fn replay_fixture_dir(dir: &Path, publisher: &EventPublisher) -> Result<ReplayStats> {
        let entries = fs::read_dir(dir).map_err(|error| {
            GatewayError::Transport(format!(
                "cannot read fixture directory {}: {error}",
                dir.display()
            ))
        })?;
        let mut rest_files: Vec<PathBuf> = Vec::new();
        let mut ws_files: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                GatewayError::Transport(format!("cannot read fixture directory entry: {error}"))
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with("rest_l2book_") && name.ends_with(".json") {
                rest_files.push(path);
            } else if name.starts_with("ws_") && name.ends_with(".jsonl") {
                ws_files.push(path);
            }
        }
        rest_files.sort();
        ws_files.sort();
        if rest_files.is_empty() && ws_files.is_empty() {
            return Err(GatewayError::Config(format!(
                "no Hyperliquid fixture files (rest_l2book_*.json, ws_*.jsonl) found in {}",
                dir.display()
            )));
        }

        let mut stats = ReplayStats::default();
        for file in &rest_files {
            replay_rest_file(file, publisher, &mut stats)?;
        }
        for file in &ws_files {
            replay_ws_file(file, publisher, &mut stats)?;
        }
        Ok(stats)
    }
}

fn replay_rest_file(
    file: &Path,
    publisher: &EventPublisher,
    stats: &mut ReplayStats,
) -> Result<()> {
    let text = read_fixture(file)?;
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        GatewayError::protocol(format!("{}: invalid JSON: {error}", file.display()))
    })?;
    let coin = value.get("coin").and_then(Value::as_str).ok_or_else(|| {
        GatewayError::protocol(format!("{}: missing string \"coin\"", file.display()))
    })?;
    match normalize_perp_coin(coin) {
        Ok(symbol) => match rest_l2book_to_snapshot(&value, &symbol, &MessageContext) {
            Ok(snapshot) => {
                stats.snapshots += 1;
                replay_publish(publisher, stats, MarketEvent::OrderBookSnapshot(snapshot));
            }
            Err(error) => {
                stats.errors += 1;
                warn!(file = %file.display(), coin = %coin, error = %error, "failed to convert REST l2Book fixture");
            }
        },
        Err(error) => {
            stats.errors += 1;
            warn!(file = %file.display(), coin = %coin, error = %error, "invalid coin in REST l2Book fixture");
        }
    }
    Ok(())
}

fn replay_ws_file(file: &Path, publisher: &EventPublisher, stats: &mut ReplayStats) -> Result<()> {
    let text = read_fixture(file)?;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = index + 1;
        let payload = match unwrap_recorded_ws_line(line) {
            Ok(payload) => payload,
            Err(error) => {
                stats.errors += 1;
                warn!(file = %file.display(), line = line_no, error = %error, "unreadable recorded websocket line");
                continue;
            }
        };
        let message = match parse_ws_value(&payload) {
            Ok(message) => message,
            Err(error) => {
                stats.errors += 1;
                warn!(file = %file.display(), line = line_no, error = %error, "failed to parse recorded websocket frame");
                continue;
            }
        };
        replay_message(message, publisher, stats, file, line_no);
    }
    Ok(())
}

fn replay_message(
    message: HyperliquidWsMessage,
    publisher: &EventPublisher,
    stats: &mut ReplayStats,
    file: &Path,
    line_no: usize,
) {
    match message {
        HyperliquidWsMessage::Pong | HyperliquidWsMessage::SubscriptionResponse { .. } => {}
        HyperliquidWsMessage::L2Book(msg) => match normalize_perp_coin(&msg.coin) {
            Ok(symbol) => match l2book_to_snapshot(&msg, &symbol, &MessageContext) {
                Ok(snapshot) => {
                    stats.snapshots += 1;
                    replay_publish(publisher, stats, MarketEvent::OrderBookSnapshot(snapshot));
                }
                Err(error) => {
                    stats.errors += 1;
                    warn!(file = %file.display(), line = line_no, coin = %msg.coin, channel = "l2Book", error = %error, "invalid l2Book frame in fixture");
                }
            },
            Err(error) => {
                stats.errors += 1;
                warn!(file = %file.display(), line = line_no, coin = %msg.coin, channel = "l2Book", error = %error, "invalid coin in l2Book frame");
            }
        },
        HyperliquidWsMessage::Trades(trades) => {
            for trade in trades {
                let converted = match normalize_perp_coin(&trade.coin) {
                    Ok(symbol) => trade_to_tick(&trade, &symbol, &MessageContext),
                    Err(error) => Err(error),
                };
                match converted {
                    Ok(tick) => {
                        stats.trades += 1;
                        replay_publish(publisher, stats, MarketEvent::TradeTick(tick));
                    }
                    Err(error) => {
                        stats.errors += 1;
                        warn!(file = %file.display(), line = line_no, coin = %trade.coin, channel = "trades", error = %error, "invalid trade in fixture");
                    }
                }
            }
        }
        HyperliquidWsMessage::ActiveAssetCtx(msg) => {
            let converted = match normalize_perp_coin(&msg.coin) {
                Ok(symbol) => active_asset_ctx_to_funding(&msg, &symbol, &MessageContext),
                Err(error) => Err(error),
            };
            match converted {
                Ok(funding) => {
                    stats.funding += 1;
                    replay_publish(publisher, stats, MarketEvent::FundingEvent(funding));
                }
                Err(error) => {
                    stats.errors += 1;
                    warn!(file = %file.display(), line = line_no, coin = %msg.coin, channel = "activeAssetCtx", error = %error, "invalid activeAssetCtx in fixture");
                }
            }
        }
        HyperliquidWsMessage::Error(detail) => {
            stats.errors += 1;
            warn!(file = %file.display(), line = line_no, channel = "error", detail = %detail, "recorded Hyperliquid error frame skipped");
        }
        HyperliquidWsMessage::Unknown { channel } => {
            stats.errors += 1;
            warn!(file = %file.display(), line = line_no, channel = %channel, "unknown recorded Hyperliquid channel skipped");
        }
    }
}

fn replay_publish(publisher: &EventPublisher, stats: &mut ReplayStats, event: MarketEvent) -> bool {
    if let Err(error) = event.validate() {
        stats.errors += 1;
        warn!(error = %error, "replayed event failed validation");
        return false;
    }
    match publisher.try_publish(event) {
        Ok(()) => {
            stats.events += 1;
            true
        }
        Err(error) => {
            stats.errors += 1;
            warn!(error = ?error, "replay could not queue event");
            false
        }
    }
}

fn read_fixture(file: &Path) -> Result<String> {
    fs::read_to_string(file).map_err(|error| {
        GatewayError::Transport(format!("cannot read fixture {}: {error}", file.display()))
    })
}

fn find_instrument<'a>(
    coins: &'a [(String, InstrumentId)],
    coin: &str,
) -> Option<&'a InstrumentId> {
    coins
        .iter()
        .find(|(name, _)| name == coin)
        .map(|(_, symbol)| symbol)
}

fn publish_market_event(
    publisher: &EventPublisher,
    stats: &mut GatewayStats,
    event: MarketEvent,
    coin: Option<&str>,
) -> bool {
    if let Err(error) = event.validate() {
        stats.errors += 1;
        warn!(coin = ?coin, error = %error, "refusing to publish invalid market event");
        return false;
    }
    match publisher.try_publish(event) {
        Ok(()) => {
            stats.events_published += 1;
            true
        }
        Err(quant_gateway::PublishError::Full) => {
            stats.queue_drops += 1;
            warn!(coin = ?coin, "event queue full; dropped market event");
            false
        }
        Err(quant_gateway::PublishError::Closed) => {
            stats.queue_drops += 1;
            warn!(coin = ?coin, "event queue closed; dropped market event");
            false
        }
    }
}

fn publish_connection_state(
    publisher: &EventPublisher,
    stats: &mut GatewayStats,
    state: ConnectionState,
    reason: Option<String>,
) {
    let event = match ConnectionMonitor::event(None, state, reason) {
        Ok(event) => event,
        Err(error) => {
            stats.errors += 1;
            warn!(error = %error, "failed to build connection state event");
            return;
        }
    };
    debug!(state = ?state, "publishing Hyperliquid connection state");
    publish_market_event(publisher, stats, MarketEvent::ConnectionState(event), None);
}

fn publish_shutdown(publisher: &EventPublisher, stats: &mut GatewayStats) {
    publish_connection_state(
        publisher,
        stats,
        ConnectionState::Disconnected,
        Some("shutdown".to_owned()),
    );
}

enum ConnectionEnd {
    Shutdown,
    Closed(String),
    Failed(String),
}

/// Mutable state shared across connection attempts of one `run` call.
struct Session<'a> {
    config: &'a HyperliquidConfig,
    coins: &'a [(String, InstrumentId)],
    books: &'a mut HashMap<InstrumentId, L2OrderBook>,
    publisher: &'a EventPublisher,
    stats: &'a mut GatewayStats,
    backoff: &'a mut ExponentialBackoff,
    /// Set when the venue reports a subscription-level `error` frame; the read
    /// loop exits so the connection is re-established and subscriptions are
    /// re-sent (R10) instead of silently keeping a dead subscription alive.
    subscription_error: Option<String>,
}

impl Session<'_> {
    fn publish_event(&mut self, event: MarketEvent, coin: Option<&str>) {
        publish_market_event(self.publisher, self.stats, event, coin);
    }

    fn publish_state(&mut self, state: ConnectionState, reason: Option<String>) {
        publish_connection_state(self.publisher, self.stats, state, reason);
    }

    /// Outer loop: connect, supervise, back off and reconnect until shutdown
    /// is requested or the reconnect budget is exhausted.
    async fn drive(&mut self, shutdown: &mut watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                publish_shutdown(self.publisher, self.stats);
                break;
            }
            let connects_before = self.stats.connects;
            let end = self.run_connection(shutdown).await;
            match end {
                ConnectionEnd::Shutdown => {
                    self.stats.disconnects += 1;
                    break;
                }
                ConnectionEnd::Closed(reason) | ConnectionEnd::Failed(reason) => {
                    if self.stats.connects > connects_before {
                        self.stats.disconnects += 1;
                    }
                    warn!(
                        reason = %reason,
                        connects = self.stats.connects,
                        attempt = self.backoff.attempt() + 1,
                        "Hyperliquid websocket connection ended; scheduling reconnect"
                    );
                    self.publish_state(ConnectionState::Disconnected, Some(reason));
                    if *shutdown.borrow() {
                        publish_shutdown(self.publisher, self.stats);
                        break;
                    }
                    let Some(delay) = self.backoff.next_delay() else {
                        warn!(
                            attempts = self.backoff.attempt(),
                            "reconnect attempts exhausted; stopping Hyperliquid gateway loop"
                        );
                        break;
                    };
                    self.stats.reconnects += 1;
                    let attempt = self.backoff.attempt();
                    info!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "waiting before reconnecting to Hyperliquid websocket"
                    );
                    self.publish_state(
                        ConnectionState::Reconnecting,
                        Some(format!("reconnect attempt {attempt} in {delay:?}")),
                    );
                    let shutdown_requested = tokio::select! {
                        () = tokio::time::sleep(delay) => *shutdown.borrow(),
                        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
                    };
                    if shutdown_requested {
                        publish_shutdown(self.publisher, self.stats);
                        break;
                    }
                }
            }
        }
    }

    async fn run_connection(&mut self, shutdown: &mut watch::Receiver<bool>) -> ConnectionEnd {
        let config = self.config;
        self.subscription_error = None;
        let connect_timeout = Duration::from_millis(config.gateway.read_timeout_ms);
        let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(config.gateway.max_message_bytes))
            .max_frame_size(Some(config.gateway.max_message_bytes));
        let connect = tokio_tungstenite::connect_async_with_config(
            config.ws_url.as_str(),
            Some(ws_config),
            false,
        );
        let (mut ws, _response) = match tokio::time::timeout(connect_timeout, connect).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => {
                return ConnectionEnd::Failed(format!("websocket connect failed: {error}"));
            }
            Err(_) => {
                return ConnectionEnd::Failed(format!(
                    "websocket connect timed out after {connect_timeout:?}"
                ));
            }
        };

        // Subscribe before counting the connection as established; the venue
        // answers with `subscriptionResponse` frames and `error` frames.
        let mut subscription_types: Vec<&str> = vec!["l2Book"];
        if config.include_trades {
            subscription_types.push("trades");
        }
        if config.include_asset_ctx {
            subscription_types.push("activeAssetCtx");
        }
        for (coin, _) in self.coins {
            for subscription_type in &subscription_types {
                let frame = subscription_frame(subscription_type, coin);
                if let Err(error) = ws.send(Message::Text(frame.into())).await {
                    return ConnectionEnd::Failed(format!(
                        "failed to send {subscription_type} subscription for {coin}: {error}"
                    ));
                }
                debug!(coin = %coin, subscription = %subscription_type, "sent Hyperliquid subscription");
            }
        }

        self.stats.connects += 1;
        let heartbeat = config.gateway.heartbeat;
        let mut monitor = ConnectionMonitor::new(heartbeat);
        monitor.on_connected(Instant::now());
        self.publish_state(ConnectionState::Connected, None);

        // Poll often enough that ping, pong-timeout and staleness deadlines are
        // honoured with margin relative to the configured intervals.
        let tick_ms = (heartbeat.ping_interval_ms / 4).clamp(1, 1_000);
        let mut ticker = tokio::time::interval(Duration::from_millis(tick_ms));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await; // consume the immediate first tick

        loop {
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        let now = Instant::now();
                        monitor.on_disconnected(now, "shutdown");
                        self.publish_state(ConnectionState::Disconnected, Some("shutdown".to_owned()));
                        return ConnectionEnd::Shutdown;
                    }
                }
                incoming = ws.next() => {
                    let now = Instant::now();
                    match incoming {
                        None => return ConnectionEnd::Closed("websocket stream ended".to_owned()),
                        Some(Err(error)) => {
                            return ConnectionEnd::Failed(format!("websocket read error: {error}"));
                        }
                        Some(Ok(frame)) => match frame {
                            Message::Text(text) => {
                                self.handle_inbound_text(text.as_str(), &mut monitor, now);
                                if let Some(detail) = self.subscription_error.take() {
                                    return ConnectionEnd::Failed(format!(
                                        "Hyperliquid error frame (subscription rejected): {detail}"
                                    ));
                                }
                            }
                            Message::Binary(bytes) => match std::str::from_utf8(&bytes) {
                                Ok(text) => {
                                    self.handle_inbound_text(text, &mut monitor, now);
                                    if let Some(detail) = self.subscription_error.take() {
                                        return ConnectionEnd::Failed(format!(
                                            "Hyperliquid error frame (subscription rejected): {detail}"
                                        ));
                                    }
                                }
                                Err(_) => {
                                    self.stats.errors += 1;
                                    warn!(channel = "binary", "ignoring non-UTF8 binary websocket frame");
                                }
                            },
                            Message::Ping(payload) => {
                                // Answer protocol-level pings; ignore send failures
                                // here, the next read exposes a dead socket.
                                if ws.send(Message::Pong(payload)).await.is_err() {
                                    return ConnectionEnd::Failed("failed to reply to websocket ping frame".to_owned());
                                }
                            }
                            Message::Pong(_) => {
                                if let Some(recovered) = monitor.on_message(now) {
                                    self.publish_state(recovered, None);
                                }
                                monitor.on_pong(now);
                            }
                            Message::Close(_) => {
                                return ConnectionEnd::Closed("websocket closed by peer".to_owned());
                            }
                            Message::Frame(_) => {}
                        },
                    }
                }
                _ = ticker.tick() => {
                    let now = Instant::now();
                    if let Some(new_state) = monitor.evaluate(now) {
                        let reason = monitor.last_reason().map(str::to_owned);
                        debug!(state = ?new_state, silence_ms = monitor.silence(now).as_millis() as u64, "Hyperliquid connection liveness changed");
                        self.publish_state(new_state, reason);
                    }
                    if let Some(error) = monitor.heartbeat_error(now) {
                        return ConnectionEnd::Failed(error.to_string());
                    }
                    if monitor.should_ping(now) {
                        if let Err(error) = ws.send(Message::Text(PING_FRAME.into())).await {
                            return ConnectionEnd::Failed(format!("failed to send heartbeat ping: {error}"));
                        }
                        monitor.on_ping_sent(now);
                        self.stats.pings_sent += 1;
                        debug!(pings_sent = self.stats.pings_sent, "sent Hyperliquid heartbeat ping");
                    }
                }
            }
        }
    }

    fn handle_inbound_text(&mut self, text: &str, monitor: &mut ConnectionMonitor, now: Instant) {
        if text.len() > self.config.gateway.max_message_bytes {
            self.stats.errors += 1;
            warn!(
                bytes = text.len(),
                limit = self.config.gateway.max_message_bytes,
                "ignoring oversized Hyperliquid websocket frame"
            );
            return;
        }
        if let Some(recovered) = monitor.on_message(now) {
            self.publish_state(recovered, None);
        }
        let parsed = parse_ws_message(text);
        self.handle_message(parsed, monitor, now);
    }

    fn handle_message(
        &mut self,
        parsed: Result<HyperliquidWsMessage>,
        monitor: &mut ConnectionMonitor,
        now: Instant,
    ) {
        match parsed {
            Err(error) => {
                self.stats.errors += 1;
                warn!(channel = "parse", error = %error, "failed to parse Hyperliquid websocket frame");
            }
            Ok(HyperliquidWsMessage::Pong) => {
                monitor.on_pong(now);
                debug!("received Hyperliquid heartbeat pong");
            }
            Ok(HyperliquidWsMessage::SubscriptionResponse {
                subscription_type,
                coin,
            }) => {
                self.backoff.reset();
                info!(subscription = %subscription_type, coin = ?coin, "Hyperliquid subscription acknowledged");
            }
            Ok(HyperliquidWsMessage::L2Book(msg)) => {
                self.backoff.reset();
                let Some(symbol) = find_instrument(self.coins, &msg.coin) else {
                    self.stats.errors += 1;
                    warn!(coin = %msg.coin, channel = "l2Book", "received l2Book for a coin that is not subscribed");
                    return;
                };
                let snapshot = match l2book_to_snapshot(&msg, symbol, &MessageContext) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        self.stats.errors += 1;
                        warn!(coin = %msg.coin, channel = "l2Book", error = %error, "invalid l2Book message");
                        return;
                    }
                };
                let applied = match self.books.get_mut(symbol) {
                    Some(book) => book.apply_snapshot(&snapshot).map_err(GatewayError::from),
                    None => Err(GatewayError::Protocol(
                        "no local book registered for subscribed coin".into(),
                    )),
                };
                match applied {
                    Ok(()) => {
                        self.stats.snapshots += 1;
                        debug!(coin = %msg.coin, bids = snapshot.bids.len(), asks = snapshot.asks.len(), "replaced local book with l2Book snapshot");
                        self.publish_event(
                            MarketEvent::OrderBookSnapshot(snapshot),
                            Some(&msg.coin),
                        );
                    }
                    Err(error) => {
                        self.stats.errors += 1;
                        warn!(coin = %msg.coin, channel = "l2Book", error = %error, "failed to apply l2Book snapshot to local book");
                    }
                }
            }
            Ok(HyperliquidWsMessage::Trades(trades)) => {
                self.backoff.reset();
                for trade in trades {
                    let converted = match find_instrument(self.coins, &trade.coin) {
                        Some(symbol) => trade_to_tick(&trade, symbol, &MessageContext),
                        None => Err(GatewayError::Protocol(format!(
                            "trade for unsubscribed coin {:?}",
                            trade.coin
                        ))),
                    };
                    match converted {
                        Ok(tick) => {
                            self.stats.trades += 1;
                            self.publish_event(MarketEvent::TradeTick(tick), Some(&trade.coin));
                        }
                        Err(error) => {
                            self.stats.errors += 1;
                            warn!(coin = %trade.coin, channel = "trades", error = %error, "invalid Hyperliquid trade message");
                        }
                    }
                }
            }
            Ok(HyperliquidWsMessage::ActiveAssetCtx(msg)) => {
                self.backoff.reset();
                let converted = match find_instrument(self.coins, &msg.coin) {
                    Some(symbol) => active_asset_ctx_to_funding(&msg, symbol, &MessageContext),
                    None => Err(GatewayError::Protocol(format!(
                        "activeAssetCtx for unsubscribed coin {:?}",
                        msg.coin
                    ))),
                };
                match converted {
                    Ok(funding) => {
                        self.stats.funding_updates += 1;
                        self.publish_event(MarketEvent::FundingEvent(funding), Some(&msg.coin));
                    }
                    Err(error) => {
                        self.stats.errors += 1;
                        warn!(coin = %msg.coin, channel = "activeAssetCtx", error = %error, "invalid Hyperliquid activeAssetCtx message");
                    }
                }
            }
            Ok(HyperliquidWsMessage::Error(detail)) => {
                self.stats.errors += 1;
                warn!(
                    channel = "error",
                    detail = %detail,
                    "Hyperliquid returned an error frame; reconnecting to re-subscribe"
                );
                self.subscription_error = Some(detail);
            }
            Ok(HyperliquidWsMessage::Unknown { channel }) => {
                self.stats.errors += 1;
                warn!(channel = %channel, "ignoring unknown Hyperliquid websocket channel");
            }
        }
    }
}
