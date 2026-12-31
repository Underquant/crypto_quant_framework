use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use quant_core::decimal_from_str;
use quant_events::{
    ConnectionState, ConnectionStateEvent, MarketEvent, OrderBookSnapshot, TickSide,
};
use quant_gateway::testkit::{HttpResponse, MockHttpServer, MockWsServer, WsSession};
use quant_gateway::{
    bounded_event_queue, EventPublisher, EventSubscriber, GatewayConfig, HeartbeatConfig,
    ReconnectConfig,
};
use quant_hyperliquid::{
    normalize_perp_coin, GatewayStats, HyperliquidConfig, HyperliquidMarketData,
};
use quant_orderbook::{L2OrderBook, SequencePolicy};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(5);

const L2BOOK_SUB: &str = r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}"#;
const TRADES_SUB: &str = r#"{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}"#;
const ASSET_CTX_SUB: &str =
    r#"{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}"#;

fn dec(value: &str) -> rust_decimal::Decimal {
    decimal_from_str(value).expect("valid decimal")
}

fn btc() -> quant_core::InstrumentId {
    normalize_perp_coin("BTC").expect("BTC")
}

/// Gateway config with quiet heartbeat (no client pings during short tests).
fn quiet_gateway_config() -> GatewayConfig {
    GatewayConfig {
        heartbeat: HeartbeatConfig {
            ping_interval_ms: 30_000,
            stale_after_ms: 60_000,
            pong_timeout_ms: 5_000,
        },
        reconnect: ReconnectConfig {
            initial_delay_ms: 10,
            max_delay_ms: 40,
            multiplier: 2,
            jitter_bps: 0,
            max_attempts: Some(50),
        },
        read_timeout_ms: 1_000,
        ..GatewayConfig::default()
    }
}

/// REST endpoint that always answers 503 so the optional baseline is skipped
/// quickly and deterministically.
async fn unavailable_rest_server() -> MockHttpServer {
    MockHttpServer::start(|_request| HttpResponse::text(503, "baseline unavailable"))
        .await
        .expect("mock http server starts")
}

fn l2book_frame(coin: &str, time_ms: i64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> Value {
    let side = |levels: &[(&str, &str)]| -> Vec<Value> {
        levels
            .iter()
            .enumerate()
            .map(|(index, (px, sz))| json!({"px": px, "sz": sz, "n": index + 1}))
            .collect()
    };
    json!({
        "channel": "l2Book",
        "data": {
            "coin": coin,
            "time": time_ms,
            "levels": [side(bids), side(asks)]
        }
    })
}

struct Harness {
    shutdown: watch::Sender<bool>,
    handle: JoinHandle<GatewayErrorResult>,
    events: EventSubscriber,
}

type GatewayErrorResult = quant_gateway::Result<GatewayStats>;

impl Harness {
    fn start(config: HyperliquidConfig) -> Self {
        let (publisher, subscriber) = bounded_event_queue(2048).expect("bounded queue");
        let gateway = HyperliquidMarketData::new(config).expect("gateway builds");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move { gateway.run(publisher, shutdown_rx).await });
        Self {
            shutdown: shutdown_tx,
            handle,
            events: subscriber,
        }
    }

    /// Collect events until `done` is satisfied or the wait deadline expires.
    async fn wait_for_events<F>(&mut self, done: F) -> Vec<MarketEvent>
    where
        F: Fn(&[MarketEvent]) -> bool,
    {
        let mut collected = Vec::new();
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if done(&collected) {
                return collected;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for events; collected so far: {collected:?}");
            }
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Ok(Some(event)) => collected.push(event),
                Ok(None) => panic!("event stream closed early; collected: {collected:?}"),
                Err(_) => panic!("timed out waiting for events; collected so far: {collected:?}"),
            }
        }
    }

    /// Signal shutdown, await the gateway task and drain remaining events.
    async fn finish(mut self) -> (GatewayStats, Vec<MarketEvent>) {
        let _ = self.shutdown.send(true);
        let stats = tokio::time::timeout(WAIT, self.handle)
            .await
            .expect("gateway task must stop after shutdown")
            .expect("gateway task must not panic")
            .expect("gateway run returns Ok");
        let mut rest = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            rest.push(event);
        }
        (stats, rest)
    }
}

fn partition(events: &[MarketEvent]) -> Partition {
    let mut partition = Partition::default();
    for event in events {
        event.validate().expect("published event must validate");
        match event {
            MarketEvent::OrderBookSnapshot(snapshot) => partition.snapshots.push(snapshot.clone()),
            MarketEvent::TradeTick(tick) => partition.ticks.push(tick.clone()),
            MarketEvent::FundingEvent(funding) => partition.funding.push(funding.clone()),
            MarketEvent::ConnectionState(state) => partition.states.push(state.clone()),
            other => panic!("unexpected event published: {other:?}"),
        }
    }
    partition
}

#[derive(Default)]
struct Partition {
    snapshots: Vec<OrderBookSnapshot>,
    ticks: Vec<quant_events::TradeTick>,
    funding: Vec<quant_events::FundingEvent>,
    states: Vec<ConnectionStateEvent>,
}

impl Partition {
    fn states(&self) -> Vec<ConnectionState> {
        self.states.iter().map(|event| event.state).collect()
    }

    fn connected_count(&self) -> usize {
        self.states
            .iter()
            .filter(|event| event.state == ConnectionState::Connected)
            .count()
    }
}

#[tokio::test]
async fn mock_ws_end_to_end_publishes_expected_events() {
    let rest = unavailable_rest_server().await;
    let client_frames: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_on_server = Arc::clone(&client_frames);

    let server = MockWsServer::start(move |mut session: WsSession| {
        let frames = Arc::clone(&frames_on_server);
        async move {
            for _ in 0..3 {
                let Some(text) = session.recv_text(WAIT).await else {
                    return;
                };
                frames.lock().expect("mutex").push(text);
            }
            session
                .send_text(
                    r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}}"#,
                )
                .await;
            session
                .send_text(
                    r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}}"#,
                )
                .await;
            session
                .send_text(
                    r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}}"#,
                )
                .await;
            // First snapshot: 100/99 bids, 101/102 asks.
            session
                .send_json(&l2book_frame(
                    "BTC",
                    1_700_000_000_000,
                    &[("100.0", "1.0"), ("99.0", "2.0")],
                    &[("101.0", "1.5"), ("102.0", "3.0")],
                ))
                .await;
            // Second snapshot: completely different levels, must replace the first.
            session
                .send_json(&l2book_frame(
                    "BTC",
                    1_700_000_001_000,
                    &[("200.0", "4.0")],
                    &[("201.0", "5.0")],
                ))
                .await;
            let trades = json!({
                "channel": "trades",
                "data": [
                    {"coin":"BTC","side":"B","px":"200.5","sz":"0.5","time":1_700_000_001_100_i64,"hash":"0xbuy","tid":11,"users":["0xa","0xb"]},
                    {"coin":"BTC","side":"A","px":"200.6","sz":"0.25","time":1_700_000_001_200_i64,"hash":"0xsell","tid":12,"users":["0xc","0xd"]}
                ]
            });
            session.send_json(&trades).await;
            let ctx = json!({
                "channel": "activeAssetCtx",
                "data": {
                    "coin": "BTC",
                    "ctx": {
                        "funding": "0.0000125",
                        "openInterest": "12345.5",
                        "prevDayPx": "199.0",
                        "dayNtlVlm": "1000000.0",
                        "premium": "0.0001",
                        "oraclePx": "200.4",
                        "markPx": "200.5",
                        "midPx": "200.25",
                        "impactPxs": ["200.4", "200.6"],
                        "dayBaseVlm": "5000.0"
                    }
                }
            });
            session.send_json(&ctx).await;
            // Keep the session open until the client disconnects.
            while let Some(text) = session.recv_text(Duration::from_secs(2)).await {
                if text.contains("ping") {
                    session.send_text(r#"{"channel":"pong"}"#).await;
                }
            }
        }
    })
    .await
    .expect("mock ws server starts");

    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        gateway: quiet_gateway_config(),
        ..HyperliquidConfig::default()
    };
    let mut harness = Harness::start(config);
    let collected = harness
        .wait_for_events(|events| {
            let snapshots = events
                .iter()
                .filter(|event| matches!(event, MarketEvent::OrderBookSnapshot(_)))
                .count();
            let ticks = events
                .iter()
                .filter(|event| matches!(event, MarketEvent::TradeTick(_)))
                .count();
            let funding = events
                .iter()
                .any(|event| matches!(event, MarketEvent::FundingEvent(_)));
            snapshots == 2 && ticks == 2 && funding
        })
        .await;
    let (stats, remainder) = harness.finish().await;
    let mut all_events = collected;
    all_events.extend(remainder);

    // 1. The exact subscription envelopes were sent, in order.
    let frames = client_frames.lock().expect("mutex").clone();
    assert_eq!(
        frames,
        vec![
            L2BOOK_SUB.to_owned(),
            TRADES_SUB.to_owned(),
            ASSET_CTX_SUB.to_owned()
        ]
    );
    let first_frame: Value = serde_json::from_str(&frames[0]).expect("subscription is JSON");
    assert_eq!(
        first_frame,
        json!({"method": "subscribe", "subscription": {"type": "l2Book", "coin": "BTC"}})
    );
    assert!(
        frames[0].find("\"type\":\"l2Book\"").expect("type present")
            < frames[0].find("\"coin\":\"BTC\"").expect("coin present"),
        "subscription envelope order must stay type-then-coin"
    );

    // 2. Snapshot events: whole-book replacement, no merge with the old levels.
    let partition = partition(&all_events);
    let symbol = btc();
    assert_eq!(partition.snapshots.len(), 2);
    let first = &partition.snapshots[0];
    assert_eq!(first.symbol, symbol);
    assert!(first.is_snapshot);
    assert_eq!(first.sequence, None);
    assert_eq!(first.bids.len(), 2);
    assert_eq!(first.asks.len(), 2);
    let first_bids: Vec<_> = first.bids.iter().map(|level| level.price.value()).collect();
    assert_eq!(first_bids, vec![dec("100.0"), dec("99.0")]);
    let first_asks: Vec<_> = first.asks.iter().map(|level| level.price.value()).collect();
    assert_eq!(first_asks, vec![dec("101.0"), dec("102.0")]);
    assert_eq!(
        first
            .timestamp
            .exchange_ts_ns
            .expect("exchange ts")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_000
    );

    let second = &partition.snapshots[1];
    assert_eq!(second.symbol, symbol);
    assert!(second.is_snapshot);
    assert_eq!(second.sequence, None);
    assert_eq!(
        second.bids.len(),
        1,
        "old bid levels must not survive replacement"
    );
    assert_eq!(
        second.asks.len(),
        1,
        "old ask levels must not survive replacement"
    );
    assert_eq!(second.bids[0].price.value(), dec("200.0"));
    assert_eq!(second.bids[0].quantity.value(), dec("4.0"));
    assert_eq!(second.asks[0].price.value(), dec("201.0"));
    assert_eq!(second.asks[0].quantity.value(), dec("5.0"));
    assert_eq!(
        second
            .timestamp
            .exchange_ts_ns
            .expect("exchange ts")
            .epoch_ms()
            .expect("ms"),
        1_700_000_001_000
    );

    // Independent check against the order book implementation: applying both
    // snapshots in sequence leaves only the second snapshot's levels.
    let mut book =
        L2OrderBook::with_policy(symbol.clone(), SequencePolicy::HyperliquidSnapshotOnly);
    book.apply_snapshot(first).expect("first applies");
    assert!(book.is_usable());
    book.apply_snapshot(second).expect("second replaces");
    let after =
        book.snapshot(quant_events::EventTimestamps::capture_without_exchange_ts().expect("ts"));
    assert_eq!(after.bids, second.bids);
    assert_eq!(after.asks, second.asks);
    for removed in ["100.0", "99.0", "101.0", "102.0"] {
        let gone = dec(removed);
        assert!(after.bids.iter().all(|level| level.price.value() != gone));
        assert!(after.asks.iter().all(|level| level.price.value() != gone));
    }

    // 3. Trades: one TradeTick per array element, sides mapped exactly.
    assert_eq!(partition.ticks.len(), 2);
    assert_eq!(partition.ticks[0].symbol, symbol);
    assert_eq!(partition.ticks[0].side, TickSide::Buy);
    assert_eq!(partition.ticks[0].trade_id, "11");
    assert_eq!(partition.ticks[0].price.value(), dec("200.5"));
    assert_eq!(partition.ticks[0].quantity.value(), dec("0.5"));
    assert_eq!(
        partition.ticks[0]
            .timestamp
            .exchange_ts_ns
            .expect("exchange ts")
            .epoch_ms()
            .expect("ms"),
        1_700_000_001_100
    );
    assert_eq!(partition.ticks[1].symbol, symbol);
    assert_eq!(partition.ticks[1].side, TickSide::Sell);
    assert_eq!(partition.ticks[1].trade_id, "12");
    assert_eq!(partition.ticks[1].price.value(), dec("200.6"));
    assert_eq!(partition.ticks[1].quantity.value(), dec("0.25"));

    // 4. Funding update from activeAssetCtx.
    assert_eq!(partition.funding.len(), 1);
    let funding = &partition.funding[0];
    assert_eq!(funding.symbol, symbol);
    assert_eq!(funding.funding_rate, dec("0.0000125"));
    assert!(!funding.is_settled);
    assert_eq!(funding.next_funding_time, None);
    assert_eq!(funding.timestamp.exchange_ts_ns, None);

    // 5. Connection states: Connected on start, Disconnected(reason=shutdown) at exit.
    let states = partition.states();
    assert_eq!(states.first(), Some(&ConnectionState::Connected));
    assert_eq!(states.last(), Some(&ConnectionState::Disconnected));
    assert_eq!(partition.connected_count(), 1);
    let last_state = partition.states.last().expect("state events exist");
    assert_eq!(last_state.reason.as_deref(), Some("shutdown"));
    assert_eq!(last_state.symbol, None);
    assert!(partition.states.iter().all(|event| event.symbol.is_none()));

    // 6. Statistics.
    assert_eq!(stats.connects, 1);
    assert_eq!(stats.disconnects, 1);
    assert_eq!(stats.reconnects, 0);
    assert_eq!(stats.snapshots, 2);
    assert_eq!(stats.trades, 2);
    assert_eq!(stats.funding_updates, 1);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.gaps, 0);
    assert_eq!(stats.queue_drops, 0);
    assert_eq!(stats.pings_sent, 0);
    assert_eq!(stats.events_published as usize, all_events.len());
    assert_eq!(
        all_events.len(),
        2 + 2 + 1 + 2,
        "2 snapshots + 2 trades + 1 funding + Connected + Disconnected(shutdown)"
    );
}

#[tokio::test]
async fn subscription_filters_respect_include_flags() {
    let rest = unavailable_rest_server().await;
    let client_frames: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_on_server = Arc::clone(&client_frames);

    let server = MockWsServer::start(move |mut session: WsSession| {
        let frames = Arc::clone(&frames_on_server);
        async move {
            if let Some(text) = session.recv_text(WAIT).await {
                frames.lock().expect("mutex").push(text);
            }
            session
                .send_json(&l2book_frame(
                    "BTC",
                    1_700_000_000_000,
                    &[("100.0", "1.0")],
                    &[("101.0", "1.0")],
                ))
                .await;
            while session.recv_text(Duration::from_secs(2)).await.is_some() {}
        }
    })
    .await
    .expect("mock ws server starts");

    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        include_trades: false,
        include_asset_ctx: false,
        gateway: quiet_gateway_config(),
        ..HyperliquidConfig::default()
    };
    let mut harness = Harness::start(config);
    let collected = harness
        .wait_for_events(|events| {
            events
                .iter()
                .any(|event| matches!(event, MarketEvent::OrderBookSnapshot(_)))
        })
        .await;
    let (stats, remainder) = harness.finish().await;
    let mut all_events = collected;
    all_events.extend(remainder);

    let frames = client_frames.lock().expect("mutex").clone();
    assert_eq!(
        frames,
        vec![L2BOOK_SUB.to_owned()],
        "only l2Book is subscribed"
    );
    let partition = partition(&all_events);
    assert_eq!(partition.snapshots.len(), 1);
    assert!(partition.ticks.is_empty());
    assert!(partition.funding.is_empty());
    assert_eq!(stats.snapshots, 1);
    assert_eq!(stats.trades, 0);
    assert_eq!(stats.funding_updates, 0);
    assert_eq!(stats.errors, 0);
}

#[tokio::test]
async fn missing_pong_triggers_reconnect_and_repeated_pings() {
    let rest = unavailable_rest_server().await;
    let connections = Arc::new(AtomicUsize::new(0));
    let pings_seen = Arc::new(AtomicUsize::new(0));
    let connections_on_server = Arc::clone(&connections);
    let pings_on_server = Arc::clone(&pings_seen);

    let server = MockWsServer::start(move |mut session: WsSession| {
        let connections = Arc::clone(&connections_on_server);
        let pings = Arc::clone(&pings_on_server);
        async move {
            for _ in 0..3 {
                if session.recv_text(WAIT).await.is_none() {
                    return;
                }
            }
            connections.fetch_add(1, Ordering::SeqCst);
            // Deliberately never answer pings with a pong.
            while let Some(text) = session.recv_text(Duration::from_secs(2)).await {
                if text.contains("\"method\":\"ping\"") {
                    pings.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    })
    .await
    .expect("mock ws server starts");

    let gateway = GatewayConfig {
        heartbeat: HeartbeatConfig {
            ping_interval_ms: 50,
            pong_timeout_ms: 80,
            stale_after_ms: 200,
        },
        reconnect: ReconnectConfig {
            initial_delay_ms: 10,
            max_delay_ms: 20,
            multiplier: 2,
            jitter_bps: 0,
            max_attempts: Some(100),
        },
        read_timeout_ms: 1_000,
        ..GatewayConfig::default()
    };
    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        gateway,
        ..HyperliquidConfig::default()
    };
    let harness = Harness::start(config);

    let deadline = tokio::time::Instant::now() + WAIT;
    while connections.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway did not reconnect after pong timeout (subscriptions seen: {})",
            connections.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (stats, events) = harness.finish().await;
    let partition = partition(&events);

    assert!(
        stats.connects >= 2,
        "client must reconnect after pong timeout: {stats:?}"
    );
    assert!(
        stats.reconnects >= 1,
        "reconnect attempts counted: {stats:?}"
    );
    assert!(
        stats.disconnects >= 1,
        "first connection counted as disconnected"
    );
    assert!(stats.pings_sent >= 1, "client must send heartbeat pings");
    assert!(
        pings_seen.load(Ordering::SeqCst) >= 1,
        "server observed pings"
    );
    assert_eq!(stats.errors, 0, "no protocol errors in this scenario");
    assert_eq!(stats.gaps, 0);

    let states = partition.states();
    assert!(
        partition.connected_count() >= 2,
        "expected at least two Connected events, got {states:?}"
    );
    assert!(
        states.contains(&ConnectionState::Reconnecting),
        "expected Reconnecting event, got {states:?}"
    );
    assert!(
        states.contains(&ConnectionState::Disconnected),
        "expected Disconnected event, got {states:?}"
    );
    assert_eq!(states.last(), Some(&ConnectionState::Disconnected));
    let last_state = partition.states.last().expect("state events exist");
    assert_eq!(last_state.reason.as_deref(), Some("shutdown"));
}

#[tokio::test]
async fn pong_responses_keep_connection_alive() {
    let rest = unavailable_rest_server().await;
    let pings_seen = Arc::new(AtomicUsize::new(0));
    let pings_on_server = Arc::clone(&pings_seen);
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_on_server = Arc::clone(&connections);

    let server = MockWsServer::start(move |mut session: WsSession| {
        let pings = Arc::clone(&pings_on_server);
        let connections = Arc::clone(&connections_on_server);
        async move {
            for _ in 0..3 {
                if session.recv_text(WAIT).await.is_none() {
                    return;
                }
            }
            connections.fetch_add(1, Ordering::SeqCst);
            session
                .send_json(&l2book_frame(
                    "BTC",
                    1_700_000_000_000,
                    &[("100.0", "1.0")],
                    &[("101.0", "1.0")],
                ))
                .await;
            while let Some(text) = session.recv_text(Duration::from_secs(2)).await {
                if text.contains("\"method\":\"ping\"") {
                    pings.fetch_add(1, Ordering::SeqCst);
                    session.send_text(r#"{"channel":"pong"}"#).await;
                }
            }
        }
    })
    .await
    .expect("mock ws server starts");

    let gateway = GatewayConfig {
        heartbeat: HeartbeatConfig {
            ping_interval_ms: 40,
            pong_timeout_ms: 200,
            stale_after_ms: 400,
        },
        reconnect: ReconnectConfig {
            initial_delay_ms: 10,
            max_delay_ms: 20,
            multiplier: 2,
            jitter_bps: 0,
            max_attempts: Some(50),
        },
        read_timeout_ms: 1_000,
        ..GatewayConfig::default()
    };
    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        gateway,
        ..HyperliquidConfig::default()
    };
    let mut harness = Harness::start(config);
    let collected = harness
        .wait_for_events(|events| {
            events
                .iter()
                .any(|event| matches!(event, MarketEvent::OrderBookSnapshot(_)))
        })
        .await;
    // Let the heartbeat run for several ping intervals.
    tokio::time::sleep(Duration::from_millis(450)).await;
    let (stats, remainder) = harness.finish().await;
    let mut all_events = collected;
    all_events.extend(remainder);
    let partition = partition(&all_events);

    assert_eq!(
        stats.connects, 1,
        "pong replies must keep the one connection: {stats:?}"
    );
    assert_eq!(
        stats.reconnects, 0,
        "no reconnect when pongs arrive: {stats:?}"
    );
    assert_eq!(stats.disconnects, 1, "single connection ended by shutdown");
    assert!(
        stats.pings_sent >= 2,
        "expected multiple heartbeat pings in 450ms at a 40ms interval, got {}",
        stats.pings_sent
    );
    assert!(pings_seen.load(Ordering::SeqCst) >= 2);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert_eq!(stats.errors, 0);

    let states = partition.states();
    assert_eq!(
        states
            .iter()
            .filter(|s| **s == ConnectionState::Connected)
            .count(),
        1
    );
    assert!(!states.contains(&ConnectionState::Reconnecting));
    assert!(!states.contains(&ConnectionState::Degraded));
    assert!(!states.contains(&ConnectionState::Stale));
    assert_eq!(states.last(), Some(&ConnectionState::Disconnected));
}

#[tokio::test]
async fn server_close_triggers_reconnect_and_full_resubscribe() {
    let rest = unavailable_rest_server().await;
    let subscriptions: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let connection_index = Arc::new(AtomicUsize::new(0));
    let subscriptions_on_server = Arc::clone(&subscriptions);
    let index_on_server = Arc::clone(&connection_index);

    let server = MockWsServer::start(move |mut session: WsSession| {
        let subscriptions = Arc::clone(&subscriptions_on_server);
        let index = Arc::clone(&index_on_server);
        async move {
            let which = index.fetch_add(1, Ordering::SeqCst);
            let mut frames = Vec::new();
            for _ in 0..3 {
                let Some(text) = session.recv_text(WAIT).await else {
                    return;
                };
                frames.push(text);
            }
            subscriptions.lock().expect("mutex").push(frames);
            session
                .send_text(
                    r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}}"#,
                )
                .await;
            let book = l2book_frame(
                "BTC",
                1_700_000_000_000 + which as i64,
                &[("100.0", "1.0")],
                &[("101.0", "1.0")],
            );
            session.send_json(&book).await;
            if which == 0 {
                // First connection drops abruptly after one snapshot.
                tokio::time::sleep(Duration::from_millis(10)).await;
                session.close().await;
                return;
            }
            while session.recv_text(Duration::from_secs(2)).await.is_some() {}
        }
    })
    .await
    .expect("mock ws server starts");

    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        gateway: quiet_gateway_config(),
        ..HyperliquidConfig::default()
    };
    let mut harness = Harness::start(config);
    let collected = harness
        .wait_for_events(|events| {
            events
                .iter()
                .filter(|event| matches!(event, MarketEvent::OrderBookSnapshot(_)))
                .count()
                >= 2
        })
        .await;
    let (stats, remainder) = harness.finish().await;
    let mut all_events = collected;
    all_events.extend(remainder);
    let partition = partition(&all_events);

    assert!(
        stats.connects >= 2,
        "second connection established: {stats:?}"
    );
    assert!(stats.reconnects >= 1, "reconnect counted: {stats:?}");
    assert!(
        stats.disconnects >= 1,
        "dropped connection counted: {stats:?}"
    );
    assert!(
        stats.snapshots >= 2,
        "each connection delivered a snapshot: {stats:?}"
    );
    assert_eq!(stats.errors, 0, "clean reconnect has no protocol errors");

    let states = partition.states();
    assert!(
        states
            .windows(2)
            .any(|pair| pair[0] == ConnectionState::Connected
                && pair[1] == ConnectionState::Disconnected),
        "expected Connected -> Disconnected transition, got {states:?}"
    );
    assert!(
        states.contains(&ConnectionState::Reconnecting),
        "expected Reconnecting event, got {states:?}"
    );
    assert!(
        partition.connected_count() >= 2,
        "second connection emitted Connected"
    );
    assert_eq!(states.last(), Some(&ConnectionState::Disconnected));
    assert_eq!(
        partition
            .states
            .last()
            .expect("state events")
            .reason
            .as_deref(),
        Some("shutdown")
    );
    assert!(!states.contains(&ConnectionState::Stale));
    assert!(!states.contains(&ConnectionState::Degraded));

    // Both connections sent the complete subscription set.
    let recorded = subscriptions.lock().expect("mutex").clone();
    assert!(
        recorded.len() >= 2,
        "observed {} connections",
        recorded.len()
    );
    let expected = vec![
        L2BOOK_SUB.to_owned(),
        TRADES_SUB.to_owned(),
        ASSET_CTX_SUB.to_owned(),
    ];
    for (index, frames) in recorded.iter().enumerate() {
        assert_eq!(frames, &expected, "connection {index} subscription set");
    }

    // Snapshots come from different connections and are both valid.
    assert_eq!(partition.snapshots[0].symbol, btc());
    assert_eq!(partition.snapshots[1].symbol, btc());
    assert_ne!(
        partition.snapshots[0].timestamp.exchange_ts_ns,
        partition.snapshots[1].timestamp.exchange_ts_ns
    );
}

#[tokio::test]
async fn error_frame_triggers_resubscribe_while_bad_payloads_and_unknown_channels_are_tolerated() {
    let rest = unavailable_rest_server().await;
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_on_server = Arc::clone(&connections);
    let server = MockWsServer::start(move |mut session: WsSession| {
        let connections = Arc::clone(&connections_on_server);
        async move {
            for _ in 0..3 {
                if session.recv_text(WAIT).await.is_none() {
                    return;
                }
            }
            let connection_index = connections.fetch_add(1, Ordering::SeqCst);
            if connection_index == 0 {
                // 1. Documented-as-possible error channel frame: the gateway must
                // treat it as a rejected subscription and reconnect to resubscribe.
                session
                    .send_text(r#"{"channel":"error","data":"Invalid subscription"}"#)
                    .await;
                while session.recv_text(Duration::from_secs(2)).await.is_some() {}
                return;
            }
            // 2. Malformed frame (not JSON).
            session.send_text("this is not json").await;
            // 3. Unknown channel.
            session
                .send_text(r#"{"channel":"allMids","data":{"mids":{"BTC":"1.0"}}}"#)
                .await;
            // 4. l2Book for a coin that was never subscribed.
            session
                .send_json(&l2book_frame(
                    "ETH",
                    1_700_000_000_500,
                    &[("2000.0", "1.0")],
                    &[("2001.0", "1.0")],
                ))
                .await;
            // 5. A valid snapshot afterwards must still be published.
            session
                .send_json(&l2book_frame(
                    "BTC",
                    1_700_000_001_000,
                    &[("300.0", "2.0")],
                    &[("301.0", "3.0")],
                ))
                .await;
            while session.recv_text(Duration::from_secs(2)).await.is_some() {}
        }
    })
    .await
    .expect("mock ws server starts");

    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        gateway: quiet_gateway_config(),
        ..HyperliquidConfig::default()
    };
    let mut harness = Harness::start(config);
    let collected = harness
        .wait_for_events(|events| {
            events
                .iter()
                .any(|event| matches!(event, MarketEvent::OrderBookSnapshot(_)))
        })
        .await;
    let (stats, remainder) = harness.finish().await;
    let mut all_events = collected;
    all_events.extend(remainder);
    let partition = partition(&all_events);

    assert_eq!(
        stats.errors, 4,
        "error frame + malformed frame + unknown channel + unsolicited coin: {stats:?}"
    );
    assert_eq!(
        connections.load(Ordering::SeqCst),
        2,
        "error frame must force exactly one reconnect and resubscribe"
    );
    assert_eq!(stats.connects, 2, "both connections counted as established");
    assert_eq!(
        stats.reconnects, 1,
        "one backoff reconnect after the error frame"
    );
    assert_eq!(stats.gaps, 0, "snapshot-only venues never emit gap counts");
    assert_eq!(stats.snapshots, 1);
    assert_eq!(partition.snapshots.len(), 1);

    let snapshot = &partition.snapshots[0];
    assert_eq!(snapshot.symbol, btc());
    assert_eq!(snapshot.bids.len(), 1);
    assert_eq!(snapshot.bids[0].price.value(), dec("300.0"));
    assert_eq!(snapshot.asks[0].price.value(), dec("301.0"));
    assert_eq!(
        snapshot
            .timestamp
            .exchange_ts_ns
            .expect("exchange ts")
            .epoch_ms()
            .expect("ms"),
        1_700_000_001_000,
        "only the valid BTC snapshot is published after the errors"
    );

    let states = partition.states();
    assert_eq!(states.first(), Some(&ConnectionState::Connected));
    assert_eq!(states.last(), Some(&ConnectionState::Disconnected));
    assert_eq!(partition.connected_count(), 2);
    assert!(states.contains(&ConnectionState::Reconnecting));
    assert_eq!(stats.disconnects, 2);
}

#[tokio::test]
async fn full_queue_drops_events_without_blocking_the_read_loop() {
    let rest = unavailable_rest_server().await;
    let server = MockWsServer::start(move |mut session: WsSession| async move {
        for _ in 0..3 {
            if session.recv_text(WAIT).await.is_none() {
                return;
            }
        }
        for index in 0..5 {
            let time_ms = 1_700_000_000_000 + index;
            session
                .send_json(&l2book_frame(
                    "BTC",
                    time_ms,
                    &[("100.0", "1.0")],
                    &[("101.0", "1.0")],
                ))
                .await;
        }
        while session.recv_text(Duration::from_secs(2)).await.is_some() {}
    })
    .await
    .expect("mock ws server starts");

    let config = HyperliquidConfig {
        rest_url: format!("{}/info", rest.base_url),
        ws_url: server.url.clone(),
        gateway: quiet_gateway_config(),
        ..HyperliquidConfig::default()
    };
    let (publisher, mut subscriber): (EventPublisher, EventSubscriber) =
        bounded_event_queue(3).expect("capacity-3 queue");
    let gateway = HyperliquidMarketData::new(config).expect("gateway builds");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handle = tokio::spawn(async move { gateway.run(publisher, shutdown_rx).await });

    // Wait until the producer has attempted Connected + 5 snapshots.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let published = subscriber.metrics().published();
        let dropped = subscriber.metrics().dropped();
        if published + dropped >= 6 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway stalled on a full queue: published={published} dropped={dropped}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let _ = shutdown_tx.send(true);
    let stats = tokio::time::timeout(WAIT, handle)
        .await
        .expect("gateway stops even with a full queue")
        .expect("task joins")
        .expect("run returns Ok");

    assert_eq!(
        subscriber.metrics().published(),
        3,
        "queue holds Connected + 2 snapshots"
    );
    assert!(stats.queue_drops >= 1, "drops are counted: {stats:?}");
    assert_eq!(
        stats.snapshots, 5,
        "read loop processed every snapshot: {stats:?}"
    );
    assert_eq!(stats.errors, 0);
    assert_eq!(
        stats.events_published + stats.queue_drops,
        stats.snapshots + stats.connects + 1,
        "every publish attempt is either published or dropped"
    );
    let mut received = Vec::new();
    while let Ok(event) = subscriber.try_recv() {
        received.push(event);
    }
    assert_eq!(received.len(), 3);
    assert!(matches!(received[0], MarketEvent::ConnectionState(_)));
    match &received[1] {
        MarketEvent::OrderBookSnapshot(snapshot) => {
            assert_eq!(
                snapshot
                    .timestamp
                    .exchange_ts_ns
                    .expect("ts")
                    .epoch_ms()
                    .expect("ms"),
                1_700_000_000_000
            );
        }
        other => panic!("expected snapshot, got {other:?}"),
    }
    match &received[2] {
        MarketEvent::OrderBookSnapshot(snapshot) => {
            assert_eq!(
                snapshot
                    .timestamp
                    .exchange_ts_ns
                    .expect("ts")
                    .epoch_ms()
                    .expect("ms"),
                1_700_000_000_001,
                "queue keeps FIFO order: Connected, then the first two snapshots"
            );
        }
        other => panic!("expected snapshot, got {other:?}"),
    }
}
