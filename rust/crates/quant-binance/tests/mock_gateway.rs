//! End-to-end tests for [`BinanceMarketData::run`] against local mock
//! WebSocket/HTTP servers (`quant_gateway::testkit`). No public network or
//! credentials are involved.
//!
//! Covered scenarios:
//! - snapshot synchronisation, sequence gap, `Gap` event and automatic
//!   re-snapshot recovery;
//! - reconnect after the server closes the first connection;
//! - HTTP 429 + `Retry-After` during snapshot fetch, waiting and retrying;
//! - heartbeat staleness on a silent server (Degraded/Stale → reconnect);
//! - market-route connection publishing `aggTrade` → `TradeTick` and
//!   `markPriceUpdate` → `FundingEvent`;
//! - bounded queue overflow on a delta forcing resynchronisation and recovery.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use quant_binance::{BinanceMarketData, BinanceUsdmConfig, GatewayStats};
use quant_core::{decimal_from_str, InstrumentId, MarketType, VenueId};
use quant_events::{
    ConnectionState, ConnectionStateEvent, FundingEvent, MarketEvent, OrderBookDelta,
    OrderBookSnapshot, TickSide, TradeTick,
};
use quant_gateway::testkit::{HttpRequest, HttpResponse, MockHttpServer, MockWsServer, WsSession};
use quant_gateway::{
    bounded_event_queue, GatewayConfig, HeartbeatConfig, QueueConfig, RateLimitConfig,
    ReconnectConfig,
};
use quant_orderbook::{ApplyOutcome, L2OrderBook};
use serde_json::{json, Value};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn gateway_config() -> GatewayConfig {
    GatewayConfig {
        queue: QueueConfig { capacity: 256 },
        reconnect: ReconnectConfig {
            initial_delay_ms: 10,
            max_delay_ms: 40,
            multiplier: 2,
            jitter_bps: 0,
            max_attempts: Some(20),
        },
        // Long stale window so only tests that opt in exercise heartbeat expiry.
        heartbeat: HeartbeatConfig {
            ping_interval_ms: 5_000,
            stale_after_ms: 15_000,
            pong_timeout_ms: 1_000,
        },
        rest_rate_limit: RateLimitConfig {
            capacity: 2_400,
            refill_per_minute: 140_000,
        },
        max_message_bytes: 64 * 1024,
        max_buffered_deltas: 64,
        resnapshot_cooldown_ms: 0,
        read_timeout_ms: 5_000,
    }
}

fn base_config(rest_base_url: &str, public_ws_url: &str) -> BinanceUsdmConfig {
    BinanceUsdmConfig {
        rest_base_url: rest_base_url.to_owned(),
        ws_url: "ws://127.0.0.1:1".to_owned(),
        ws_public_url: Some(public_ws_url.to_owned()),
        ws_market_url: None,
        symbols: vec!["BTCUSDT".to_owned()],
        gateway: gateway_config(),
        depth_speed: "100ms".to_owned(),
        include_trades: false,
        include_mark_price: false,
    }
}

fn instrument() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("instrument")
}

fn exchange_info_json() -> Value {
    json!({
        "timezone": "UTC",
        "serverTime": 1_700_000_000_000_u64,
        "symbols": [{
            "symbol": "BTCUSDT",
            "contractType": "PERPETUAL",
            "status": "TRADING",
            "baseAsset": "BTC",
            "quoteAsset": "USDT",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
                {"filterType": "LOT_SIZE", "stepSize": "0.001"},
                {"filterType": "MIN_NOTIONAL", "notional": "5"}
            ]
        }]
    })
}

fn depth_snapshot_json(last_update_id: u64, bids: &[[&str; 2]], asks: &[[&str; 2]]) -> Value {
    json!({
        "lastUpdateId": last_update_id,
        "E": 1_700_000_000_100_u64,
        "T": 1_700_000_000_099_u64,
        "bids": bids,
        "asks": asks,
    })
}

fn depth_frame(first: u64, last: u64, prev: u64, bids: &[[&str; 2]], asks: &[[&str; 2]]) -> String {
    json!({
        "stream": "btcusdt@depth@100ms",
        "data": {
            "e": "depthUpdate",
            "E": 1_700_000_000_200_u64,
            "T": 1_700_000_000_199_u64,
            "s": "BTCUSDT",
            "U": first,
            "u": last,
            "pu": prev,
            "b": bids,
            "a": asks,
        }
    })
    .to_string()
}

fn agg_trade_frame(
    id: u64,
    price: &str,
    qty: &str,
    event_ms: u64,
    trade_ms: u64,
    maker: bool,
) -> String {
    json!({
        "stream": "btcusdt@aggTrade",
        "data": {
            "e": "aggTrade",
            "E": event_ms,
            "T": trade_ms,
            "s": "BTCUSDT",
            "a": id,
            "p": price,
            "q": qty,
            "f": 1,
            "l": 2,
            "m": maker,
            "nq": qty,
            "st": 1
        }
    })
    .to_string()
}

fn mark_price_frame(event_ms: u64, rate: &str, next_funding_ms: u64) -> String {
    json!({
        "stream": "btcusdt@markPrice@1s",
        "data": {
            "e": "markPriceUpdate",
            "E": event_ms,
            "s": "BTCUSDT",
            "p": "51010.0",
            "i": "51020.0",
            "P": "51030.0",
            "r": rate,
            "T": next_funding_ms,
            "ap": "50990.0",
            "st": 1
        }
    })
    .to_string()
}

struct MockRest {
    server: MockHttpServer,
    depth_requests: Arc<AtomicUsize>,
    exchange_info_requests: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
}

impl MockRest {
    async fn start<F>(depth_responder: F) -> Self
    where
        F: Fn(usize, &HttpRequest) -> HttpResponse + Send + Sync + 'static,
    {
        let depth_requests = Arc::new(AtomicUsize::new(0));
        let exchange_info_requests = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responder = Arc::new(depth_responder);
        let depth_counter = Arc::clone(&depth_requests);
        let exchange_counter = Arc::clone(&exchange_info_requests);
        let recorded = Arc::clone(&requests);
        let server = MockHttpServer::start(move |request: HttpRequest| {
            recorded
                .lock()
                .expect("requests lock")
                .push(request.clone());
            match request.path.as_str() {
                "/fapi/v1/exchangeInfo" => {
                    exchange_counter.fetch_add(1, Ordering::SeqCst);
                    HttpResponse::json(200, &exchange_info_json())
                        .with_header("X-MBX-USED-WEIGHT-1M", "5")
                }
                "/fapi/v1/depth" => {
                    let attempt = depth_counter.fetch_add(1, Ordering::SeqCst) + 1;
                    responder(attempt, &request)
                }
                other => HttpResponse::json(404, &json!({"code": -1121, "msg": other})),
            }
        })
        .await
        .expect("mock HTTP server must start");
        Self {
            server,
            depth_requests,
            exchange_info_requests,
            requests,
        }
    }

    fn base_url(&self) -> &str {
        &self.server.base_url
    }
}

fn ok_snapshot(response: Value) -> HttpResponse {
    HttpResponse::json(200, &response).with_header("X-MBX-USED-WEIGHT-1M", "25")
}

struct RunReport {
    stats: GatewayStats,
    events: Vec<MarketEvent>,
    elapsed: Duration,
}

/// Spawn the gateway, collect events until `done(&events)` holds (or timeout),
/// then shut down and return stats plus every published event.
async fn run_gateway_until(
    config: BinanceUsdmConfig,
    mut done: impl FnMut(&[MarketEvent]) -> bool,
    timeout: Duration,
) -> RunReport {
    let queue_capacity = config.gateway.queue.capacity;
    let (publisher, mut subscriber) = bounded_event_queue(queue_capacity).expect("bounded queue");
    let gateway = BinanceMarketData::new(config).expect("valid gateway config");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let started = tokio::time::Instant::now();
    let handle = tokio::spawn(async move { gateway.run(publisher, shutdown_rx).await });

    let deadline = tokio::time::Instant::now() + timeout;
    let mut events = Vec::new();
    let mut satisfied = false;
    loop {
        if done(&events) {
            satisfied = true;
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, subscriber.recv()).await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let _ = shutdown_tx.send(true);
    let stats = match tokio::time::timeout(Duration::from_secs(3), handle).await {
        Ok(Ok(Ok(stats))) => stats,
        Ok(Ok(Err(error))) => panic!("gateway run failed: {error}"),
        Ok(Err(join_error)) => panic!("gateway task panicked: {join_error}"),
        Err(_) => panic!("gateway did not stop after shutdown; events so far: {events:?}"),
    };
    let elapsed = started.elapsed();
    while let Ok(event) = subscriber.try_recv() {
        events.push(event);
    }
    assert!(
        satisfied,
        "condition not satisfied within {timeout:?}; collected events: {events:?}"
    );
    RunReport {
        stats,
        events,
        elapsed,
    }
}

fn snapshots(events: &[MarketEvent]) -> Vec<&OrderBookSnapshot> {
    events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::OrderBookSnapshot(snapshot) => Some(snapshot),
            _ => None,
        })
        .collect()
}

fn deltas(events: &[MarketEvent]) -> Vec<&OrderBookDelta> {
    events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::OrderBookDelta(delta) => Some(delta),
            _ => None,
        })
        .collect()
}

fn gap_events(events: &[MarketEvent]) -> Vec<&quant_events::GapEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::Gap(gap) => Some(gap),
            _ => None,
        })
        .collect()
}

fn connection_states(events: &[MarketEvent]) -> Vec<&ConnectionStateEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::ConnectionState(state) => Some(state),
            _ => None,
        })
        .collect()
}

fn count_state(events: &[MarketEvent], wanted: ConnectionState) -> usize {
    connection_states(events)
        .into_iter()
        .filter(|event| event.state == wanted)
        .count()
}

fn trades(events: &[MarketEvent]) -> Vec<&TradeTick> {
    events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::TradeTick(tick) => Some(tick),
            _ => None,
        })
        .collect()
}

fn funding_events(events: &[MarketEvent]) -> Vec<&FundingEvent> {
    events
        .iter()
        .filter_map(|event| match event {
            MarketEvent::FundingEvent(event) => Some(event),
            _ => None,
        })
        .collect()
}

/// Replay published order-book events through a fresh downstream book.
fn rebuild_downstream_book(events: &[MarketEvent], symbol: &InstrumentId) -> L2OrderBook {
    let mut book = L2OrderBook::new(symbol.clone());
    for event in events {
        match event {
            MarketEvent::OrderBookSnapshot(snapshot) => {
                snapshot
                    .validate()
                    .expect("published snapshot must validate");
                book.apply_snapshot(snapshot)
                    .expect("snapshot applies downstream");
            }
            MarketEvent::OrderBookDelta(delta) => {
                delta.validate().expect("published delta must validate");
                assert_eq!(
                    book.apply_delta(delta).expect("delta applies downstream"),
                    ApplyOutcome::Applied,
                    "published delta u={} must be accepted downstream",
                    delta.last_update_id
                );
            }
            MarketEvent::Gap(_) => {
                // Downstream must treat a gap as "invalidate the book and wait for
                // a fresh snapshot"; a new empty book models that invalidation.
                book = L2OrderBook::new(symbol.clone());
                assert!(
                    !book.is_usable(),
                    "downstream book must be invalidated by a gap"
                );
            }
            _ => {}
        }
    }
    book
}

/// Start a WS server whose handler sends `frames` on every connection, then
/// keeps the socket open until the test ends.
async fn start_scripted_ws(frames: Vec<String>, connections: Arc<AtomicUsize>) -> MockWsServer {
    let frames = Arc::new(frames);
    let server = MockWsServer::start(move |mut session: WsSession| {
        let frames = Arc::clone(&frames);
        let connections = Arc::clone(&connections);
        async move {
            connections.fetch_add(1, Ordering::SeqCst);
            for frame in frames.iter() {
                if !session.send_text(frame.clone()).await {
                    return;
                }
            }
            // Keep the connection open so the client does not reconnect.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    })
    .await
    .expect("mock WS server must start");
    server
}

#[tokio::test]
async fn mock_end_to_end_sync_gap_and_resnapshot_recovery() {
    let rest = MockRest::start(|attempt, request| {
        assert_eq!(request.query_param("symbol"), Some("BTCUSDT"));
        assert_eq!(request.query_param("limit"), Some("1000"));
        if attempt == 1 {
            ok_snapshot(depth_snapshot_json(
                1000,
                &[["100.00", "5.0"], ["99.00", "2.0"]],
                &[["100.10", "5.0"], ["100.20", "2.0"]],
            ))
        } else {
            ok_snapshot(depth_snapshot_json(
                1010,
                &[["100.50", "5.0"], ["100.00", "1.0"]],
                &[["100.60", "5.0"], ["100.70", "1.0"]],
            ))
        }
    })
    .await;
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let frames = vec![
        depth_frame(995, 1002, 994, &[["100.05", "1.5"]], &[]),
        depth_frame(1003, 1003, 1002, &[], &[["100.10", "0.5"]]),
        depth_frame(1004, 1004, 1003, &[["99.00", "0"]], &[]),
        // Sequence jump: U=1010 while the book expects 1005.
        depth_frame(1010, 1010, 1009, &[["100.40", "3.0"]], &[]),
        // Continues the fresh snapshot baseline (1010).
        depth_frame(1011, 1011, 1010, &[["100.45", "1.0"]], &[]),
    ];
    let ws = start_scripted_ws(frames, Arc::clone(&ws_connections)).await;
    let config = base_config(rest.base_url(), &ws.url);

    let report = run_gateway_until(
        config,
        |events| {
            snapshots(events).len() >= 2
                && !gap_events(events).is_empty()
                && deltas(events).len() >= 4
        },
        TEST_TIMEOUT,
    )
    .await;

    assert_eq!(
        ws_connections.load(Ordering::SeqCst),
        1,
        "single public connection"
    );
    assert_eq!(rest.exchange_info_requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        rest.depth_requests.load(Ordering::SeqCst),
        2,
        "one initial + one recovery snapshot"
    );

    // Recorded REST requests carry the public path and expected query.
    let recorded = rest.requests.lock().expect("requests").clone();
    let depth_requests: Vec<&HttpRequest> = recorded
        .iter()
        .filter(|request| request.path == "/fapi/v1/depth")
        .collect();
    assert_eq!(depth_requests.len(), 2);
    for request in &depth_requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.query_param("symbol"), Some("BTCUSDT"));
        assert_eq!(request.query_param("limit"), Some("1000"));
    }

    let snapshots = snapshots(&report.events);
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].sequence, Some(1000));
    assert_eq!(snapshots[1].sequence, Some(1010));
    for snapshot in &snapshots {
        assert_eq!(snapshot.symbol, instrument());
        assert_eq!(
            snapshot
                .timestamp
                .exchange_ts_ns
                .expect("snapshot E")
                .epoch_ms()
                .expect("ms"),
            1_700_000_000_100
        );
        assert!(snapshot.timestamp.receive_ts_ns.epoch_ns() > 0);
    }

    let deltas = deltas(&report.events);
    let delta_ids: Vec<u64> = deltas.iter().map(|delta| delta.last_update_id).collect();
    assert_eq!(
        delta_ids,
        vec![1002, 1003, 1004, 1011],
        "gap delta must not be applied"
    );
    for delta in &deltas {
        assert_eq!(
            delta
                .timestamp
                .exchange_ts_ns
                .expect("delta E")
                .epoch_ms()
                .expect("ms"),
            1_700_000_000_200
        );
        assert!(delta.timestamp.processing_ts_ns.epoch_ns() > 0);
        assert!(delta.timestamp.monotonic_ns > 0);
    }
    // Official first-event rule observed by the client.
    assert!(deltas[0].first_update_id <= 1001 && 1001 <= deltas[0].last_update_id);
    assert_eq!(deltas[3].first_update_id, 1011);
    assert_eq!(deltas[3].prev_update_id, 1010);

    let gaps = gap_events(&report.events);
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].symbol, instrument());
    // USD-M continuity is governed by `pu`: the book last applied u=1004, the
    // offending event carries pu=1009, so 5 update ids were never delivered.
    assert_eq!(gaps[0].expected_sequence, 1004);
    assert_eq!(gaps[0].received_sequence, 1009);
    assert_eq!(gaps[0].missing_count, 5);
    assert!(gaps[0].detected_at.epoch_ns() > 0);

    // Event ordering: snapshot(1000), deltas 1002..1004, Gap, snapshot(1010), delta 1011.
    let gap_position = report
        .events
        .iter()
        .position(|event| matches!(event, MarketEvent::Gap(_)))
        .expect("gap event");
    let second_snapshot_position = report
        .events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, MarketEvent::OrderBookSnapshot(_)))
        .nth(1)
        .map(|(index, _)| index)
        .expect("second snapshot");
    let recovery_delta_position = report
        .events
        .iter()
        .position(|event| matches!(event, MarketEvent::OrderBookDelta(delta) if delta.last_update_id == 1011))
        .expect("recovery delta");
    assert!(gap_position < second_snapshot_position);
    assert!(second_snapshot_position < recovery_delta_position);

    // Downstream reconstruction lands on the fresh snapshot + post-gap delta.
    let downstream = rebuild_downstream_book(&report.events, &instrument());
    assert!(downstream.is_usable());
    assert_eq!(downstream.last_update_id(), Some(1011));
    // Recovery snapshot bid 100.50 dominates the 100.45 bid added by delta 1011.
    assert_eq!(downstream.best_bid().expect("bid").0.to_string(), "100.50");
    assert_eq!(downstream.best_ask().expect("ask").0.to_string(), "100.60");

    // Counters.
    let stats = report.stats;
    assert_eq!(stats.connects, 1);
    assert_eq!(stats.disconnects, 1);
    assert_eq!(stats.snapshots, 2);
    assert_eq!(stats.deltas_applied, 4);
    assert_eq!(stats.gaps, 1);
    assert!(stats.resyncs >= 1);
    assert_eq!(stats.queue_drops, 0);
    assert_eq!(stats.protocol_errors, 0);
    assert_eq!(stats.trades, 0);
    assert_eq!(stats.funding_events, 0);
    assert_eq!(stats.events_published as usize, report.events.len());
    // Connected + Disconnected around the gap flow.
    assert_eq!(count_state(&report.events, ConnectionState::Connected), 1);
    assert_eq!(
        count_state(&report.events, ConnectionState::Disconnected),
        1
    );
    let disconnected = connection_states(&report.events)
        .into_iter()
        .find(|event| event.state == ConnectionState::Disconnected)
        .expect("disconnected event");
    assert_eq!(disconnected.reason.as_deref(), Some("shutdown"));
    assert!(disconnected.symbol.is_none());
}

#[tokio::test]
async fn mock_reconnect_after_server_close_continues_pu_chain() {
    let rest = MockRest::start(|_, _| {
        ok_snapshot(depth_snapshot_json(
            1000,
            &[["100.00", "5.0"], ["99.00", "2.0"]],
            &[["100.10", "5.0"], ["100.20", "2.0"]],
        ))
    })
    .await;
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ws_connections);
    let ws = {
        MockWsServer::start(move |mut session: WsSession| {
            let counter = Arc::clone(&counter);
            async move {
                let connection_index = counter.fetch_add(1, Ordering::SeqCst);
                let first = depth_frame(995, 1002, 994, &[["100.05", "1.5"]], &[]);
                if connection_index == 0 {
                    // First connection: deliver one delta then close.
                    let _ = session.send_text(first).await;
                    session.close().await;
                    return;
                }
                for frame in [
                    first,
                    depth_frame(1003, 1003, 1002, &[], &[["100.10", "0.5"]]),
                    depth_frame(1004, 1004, 1003, &[["100.06", "1.0"]], &[]),
                    depth_frame(1005, 1005, 1004, &[], &[["100.10", "1.0"]]),
                ] {
                    if !session.send_text(frame).await {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        })
        .await
        .expect("mock WS server")
    };
    let config = base_config(rest.base_url(), &ws.url);

    let report = run_gateway_until(
        config,
        |events| {
            deltas(events).len() >= 4
                && count_state(events, ConnectionState::Connected) >= 2
                && count_state(events, ConnectionState::Reconnecting) >= 1
        },
        Duration::from_secs(3),
    )
    .await;

    assert!(
        report.elapsed < Duration::from_secs(3),
        "reconnect scenario took {:?}",
        report.elapsed
    );
    assert_eq!(
        ws_connections.load(Ordering::SeqCst),
        2,
        "server accepted two connections"
    );
    // Every reconnect starts a fresh session: the new connection buffers its
    // first event, fetches a new snapshot and rebuilds the book from scratch.
    assert_eq!(
        rest.depth_requests.load(Ordering::SeqCst),
        2,
        "one snapshot per connection"
    );

    let stats = report.stats;
    assert_eq!(stats.connects, 2);
    assert_eq!(stats.disconnects, 2, "one server close + one shutdown");
    assert_eq!(stats.snapshots, 2);
    assert_eq!(
        stats.deltas_applied, 5,
        "conn1 applied 1002; conn2 replayed 1002 then applied 1003..1005: {}",
        stats.deltas_applied
    );
    assert_eq!(stats.gaps, 0);
    assert_eq!(stats.queue_drops, 0);
    assert_eq!(stats.protocol_errors, 0);

    let states = connection_states(&report.events);
    assert!(states
        .iter()
        .any(|event| event.state == ConnectionState::Reconnecting));
    assert_eq!(count_state(&report.events, ConnectionState::Connected), 2);
    let first_disconnect = states
        .iter()
        .find(|event| event.state == ConnectionState::Disconnected)
        .expect("disconnect before reconnect");
    assert!(
        first_disconnect.reason.is_some(),
        "disconnect event must explain why the socket dropped"
    );

    let downstream = rebuild_downstream_book(&report.events, &instrument());
    assert!(downstream.is_usable());
    assert_eq!(downstream.last_update_id(), Some(1005));
    assert_eq!(downstream.best_bid().expect("bid").0.to_string(), "100.06");
    assert_eq!(downstream.best_ask().expect("ask").0.to_string(), "100.10");
}

#[tokio::test]
async fn mock_rate_limited_snapshot_waits_for_retry_after_and_recovers() {
    let rest = MockRest::start(|attempt, _| {
        if attempt == 1 {
            HttpResponse::json(429, &json!({"code": -1003, "msg": "Too many requests"}))
                .with_header("Retry-After", "1")
                .with_header("X-MBX-USED-WEIGHT-1M", "2400")
        } else {
            ok_snapshot(depth_snapshot_json(
                1000,
                &[["100.00", "5.0"], ["99.00", "2.0"]],
                &[["100.10", "5.0"], ["100.20", "2.0"]],
            ))
        }
    })
    .await;
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let frames = vec![
        depth_frame(995, 1002, 994, &[["100.05", "1.5"]], &[]),
        depth_frame(1003, 1003, 1002, &[], &[["100.10", "0.5"]]),
        depth_frame(1004, 1004, 1003, &[["99.00", "0"]], &[]),
    ];
    let ws = start_scripted_ws(frames, Arc::clone(&ws_connections)).await;
    let config = base_config(rest.base_url(), &ws.url);

    let report = run_gateway_until(
        config,
        |events| !snapshots(events).is_empty() && deltas(events).len() >= 3,
        TEST_TIMEOUT,
    )
    .await;

    let depth_requests = rest.depth_requests.load(Ordering::SeqCst);
    assert!(
        depth_requests >= 2,
        "must retry after 429, got {depth_requests} depth requests"
    );
    assert!(
        report.elapsed >= Duration::from_millis(900),
        "Retry-After: 1 must be honoured, elapsed {:?}",
        report.elapsed
    );
    assert!(
        report.elapsed < Duration::from_secs(4),
        "test must not stall, elapsed {:?}",
        report.elapsed
    );

    let stats = report.stats;
    assert_eq!(stats.snapshots, 1);
    assert_eq!(
        stats.deltas_applied, 3,
        "all three deltas were buffered during the penalty"
    );
    assert_eq!(stats.gaps, 0);
    assert_eq!(stats.queue_drops, 0);
    assert_eq!(stats.protocol_errors, 0);
    assert_eq!(
        stats.resyncs, 0,
        "a rate-limited snapshot is retried, not a resync failure"
    );
    assert_eq!(stats.connects, 1);

    let snapshots = snapshots(&report.events);
    assert_eq!(snapshots[0].sequence, Some(1000));
    let deltas = deltas(&report.events);
    assert_eq!(
        deltas
            .iter()
            .map(|delta| delta.last_update_id)
            .collect::<Vec<_>>(),
        vec![1002, 1003, 1004]
    );
    let downstream = rebuild_downstream_book(&report.events, &instrument());
    assert!(downstream.is_usable());
    assert_eq!(downstream.last_update_id(), Some(1004));
    assert_eq!(downstream.best_bid().expect("bid").0.to_string(), "100.05");
    assert_eq!(downstream.best_ask().expect("ask").0.to_string(), "100.10");
}

#[tokio::test]
async fn mock_heartbeat_detects_silent_server_and_reconnects() {
    let rest = MockRest::start(|_, _| {
        ok_snapshot(depth_snapshot_json(
            1000,
            &[["100.00", "5.0"]],
            &[["100.10", "5.0"]],
        ))
    })
    .await;
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ws_connections);
    let ws = MockWsServer::start(move |session: WsSession| {
        let counter = Arc::clone(&counter);
        async move {
            // Hold the session inside the future: dropping it would reset the socket.
            let _session = session;
            counter.fetch_add(1, Ordering::SeqCst);
            // Completely silent: never send a frame, keep the socket open.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    })
    .await
    .expect("mock WS server");

    let mut config = base_config(rest.base_url(), &ws.url);
    config.gateway.heartbeat = HeartbeatConfig {
        ping_interval_ms: 100,
        stale_after_ms: 300,
        pong_timeout_ms: 100,
    };
    config.gateway.reconnect = ReconnectConfig {
        initial_delay_ms: 10,
        max_delay_ms: 20,
        multiplier: 2,
        jitter_bps: 0,
        max_attempts: Some(20),
    };

    let report = run_gateway_until(
        config,
        |events| {
            count_state(events, ConnectionState::Connected) >= 2
                && count_state(events, ConnectionState::Disconnected) >= 1
                && (count_state(events, ConnectionState::Stale) >= 1
                    || count_state(events, ConnectionState::Degraded) >= 1)
        },
        Duration::from_secs(3),
    )
    .await;

    assert!(
        report.elapsed < Duration::from_secs(3),
        "stale detection + reconnect took {:?}",
        report.elapsed
    );
    assert!(
        ws_connections.load(Ordering::SeqCst) >= 2,
        "server saw a reconnect"
    );
    assert!(
        rest.depth_requests.load(Ordering::SeqCst) == 0,
        "no depth data means no snapshot fetch"
    );

    let stats = report.stats;
    assert!(stats.connects >= 2, "connects {}", stats.connects);
    assert!(stats.disconnects >= 1, "disconnects {}", stats.disconnects);
    assert_eq!(stats.snapshots, 0);
    assert!(count_state(&report.events, ConnectionState::Connected) >= 2);
    assert!(count_state(&report.events, ConnectionState::Stale) >= 1);
    let stale = connection_states(&report.events)
        .into_iter()
        .find(|event| event.state == ConnectionState::Stale)
        .expect("stale event");
    assert!(
        stale
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("no inbound market data")),
        "stale reason: {:?}",
        stale.reason
    );
    let timed_out = connection_states(&report.events)
        .into_iter()
        .find(|event| {
            event.state == ConnectionState::Disconnected
                && event
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("heartbeat timeout"))
        })
        .expect("heartbeat timeout disconnect");
    assert!(timed_out.reason.is_some());
    // After the heartbeat disconnect the client publishes Reconnecting then Connected again.
    let states: Vec<ConnectionState> = connection_states(&report.events)
        .into_iter()
        .map(|event| event.state)
        .collect();
    let stale_index = states
        .iter()
        .position(|state| *state == ConnectionState::Stale)
        .expect("stale index");
    let reconnect_index = states
        .iter()
        .position(|state| *state == ConnectionState::Reconnecting)
        .expect("reconnecting index");
    assert!(stale_index < reconnect_index, "states: {states:?}");
}

#[tokio::test]
async fn mock_market_route_publishes_trade_and_funding_events() {
    let rest = MockRest::start(|_, _| {
        HttpResponse::json(
            500,
            &json!({"msg": "depth must not be requested in the market-only test"}),
        )
    })
    .await;
    // Public connection stays silent; the depth stream is not needed here.
    let public_connections = Arc::new(AtomicUsize::new(0));
    let public_ws = start_scripted_ws(Vec::new(), Arc::clone(&public_connections)).await;
    let market_connections = Arc::new(AtomicUsize::new(0));
    let frames = vec![
        agg_trade_frame(
            261_892,
            "51000.50",
            "0.010",
            1_700_000_000_500,
            1_700_000_000_400,
            true,
        ),
        agg_trade_frame(
            261_893,
            "51001.00",
            "0.020",
            1_700_000_000_600,
            1_700_000_000_550,
            false,
        ),
        mark_price_frame(1_700_000_000_700, "0.00010000", 1_700_000_400_000),
    ];
    let market_ws = start_scripted_ws(frames, Arc::clone(&market_connections)).await;

    let mut config = base_config(rest.base_url(), &public_ws.url);
    config.ws_market_url = Some(market_ws.url.clone());
    config.include_trades = true;
    config.include_mark_price = true;

    let report = run_gateway_until(
        config,
        |events| trades(events).len() >= 2 && !funding_events(events).is_empty(),
        TEST_TIMEOUT,
    )
    .await;

    assert_eq!(
        public_connections.load(Ordering::SeqCst),
        1,
        "public connection opened once"
    );
    assert_eq!(
        market_connections.load(Ordering::SeqCst),
        1,
        "market connection opened once"
    );
    assert_eq!(
        rest.depth_requests.load(Ordering::SeqCst),
        0,
        "no depth data => no snapshot request"
    );
    assert_eq!(rest.exchange_info_requests.load(Ordering::SeqCst), 1);

    let stats = report.stats;
    assert_eq!(stats.connects, 2, "one public + one market connection");
    assert_eq!(stats.disconnects, 2, "both connections close on shutdown");
    assert_eq!(stats.trades, 2);
    assert_eq!(stats.funding_events, 1);
    assert_eq!(stats.snapshots, 0);
    assert_eq!(stats.deltas_applied, 0);
    assert_eq!(stats.gaps, 0);
    assert_eq!(stats.queue_drops, 0);
    assert_eq!(stats.protocol_errors, 0);
    assert_eq!(stats.events_published as usize, report.events.len());
    assert!(count_state(&report.events, ConnectionState::Connected) >= 2);

    let trades = trades(&report.events);
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0].trade_id, "261892");
    assert_eq!(
        trades[0].side,
        TickSide::Sell,
        "m=true means buyer is maker => taker sold"
    );
    assert_eq!(
        trades[0].price.value(),
        decimal_from_str("51000.50").expect("dec")
    );
    assert_eq!(
        trades[0].quantity.value(),
        decimal_from_str("0.010").expect("dec")
    );
    assert_eq!(
        trades[0]
            .timestamp
            .exchange_ts_ns
            .expect("trade time")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_400
    );
    assert_eq!(trades[1].trade_id, "261893");
    assert_eq!(
        trades[1].side,
        TickSide::Buy,
        "m=false means buyer is taker"
    );
    assert_eq!(
        trades[1].price.value(),
        decimal_from_str("51001.00").expect("dec")
    );
    assert_eq!(
        trades[1]
            .timestamp
            .exchange_ts_ns
            .expect("trade time")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_550
    );

    let funding = funding_events(&report.events);
    assert_eq!(funding.len(), 1);
    assert_eq!(
        funding[0].funding_rate,
        decimal_from_str("0.0001").expect("dec")
    );
    assert!(
        !funding[0].is_settled,
        "live mark-price funding is unsettled"
    );
    assert_eq!(
        funding[0]
            .next_funding_time
            .expect("next funding")
            .epoch_ms()
            .expect("ms"),
        1_700_000_400_000
    );
    assert_eq!(
        funding[0]
            .timestamp
            .exchange_ts_ns
            .expect("event time")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_700
    );
    // No order book events were produced on the market connection.
    assert!(snapshots(&report.events).is_empty());
    assert!(deltas(&report.events).is_empty());
}

#[tokio::test]
async fn mock_queue_full_delta_forces_resync_and_recovers() {
    let rest = MockRest::start(|attempt, _| {
        if attempt == 1 {
            ok_snapshot(depth_snapshot_json(
                1000,
                &[["100.00", "5.0"], ["99.00", "2.0"]],
                &[["100.10", "5.0"], ["100.20", "2.0"]],
            ))
        } else {
            ok_snapshot(depth_snapshot_json(
                1020,
                &[["101.00", "5.0"], ["100.00", "1.0"]],
                &[["101.10", "5.0"], ["101.20", "1.0"]],
            ))
        }
    })
    .await;
    let ws_connections = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ws_connections);
    let ws = MockWsServer::start(move |mut session: WsSession| {
        let counter = Arc::clone(&counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            for frame in [
                depth_frame(995, 1002, 994, &[["100.05", "1.5"]], &[]),
                depth_frame(1003, 1003, 1002, &[["100.06", "1.0"]], &[]),
                depth_frame(1004, 1004, 1003, &[["100.07", "1.0"]], &[]),
                depth_frame(1005, 1005, 1004, &[["100.08", "1.0"]], &[]),
            ] {
                if !session.send_text(frame).await {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            let late = depth_frame(1021, 1021, 1020, &[["101.05", "2.0"]], &[]);
            if !session.send_text(late).await {
                return;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    })
    .await
    .expect("mock WS server");

    let mut config = base_config(rest.base_url(), &ws.url);
    // Capacity 4 holds Connected + snapshot(1000) + delta 1002 + delta 1003; the
    // delta 1004 then hits a full queue and forces a resync.
    config.gateway.queue = QueueConfig { capacity: 4 };
    config.gateway.resnapshot_cooldown_ms = 30;

    // Drive the gateway manually: keep the consumer stalled so the queue fills,
    // then drain once the resync request has been issued.
    let (publisher, mut subscriber) = bounded_event_queue(4).expect("queue");
    let gateway = BinanceMarketData::new(config).expect("gateway");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(async move { gateway.run(publisher, shutdown_rx).await });
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;

    // Phase 1: wait for the recovery snapshot request triggered by the queue drop.
    let depth_counter = Arc::clone(&rest.depth_requests);
    loop {
        if depth_counter.load(Ordering::SeqCst) >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "recovery snapshot was never requested (depth requests: {})",
            depth_counter.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    // Phase 2: drain until the recovery snapshot (sequence 1020) and the late delta arrive.
    let mut events = Vec::new();
    let mut recovered_snapshot = false;
    let mut late_delta = false;
    while !(recovered_snapshot && late_delta) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "recovery not observed; events: {events:?}"
        );
        match tokio::time::timeout(remaining, subscriber.recv()).await {
            Ok(Some(event)) => {
                match &event {
                    MarketEvent::OrderBookSnapshot(snapshot) if snapshot.sequence == Some(1020) => {
                        recovered_snapshot = true;
                    }
                    MarketEvent::OrderBookDelta(delta) if delta.last_update_id == 1021 => {
                        late_delta = true;
                    }
                    _ => {}
                }
                events.push(event);
            }
            Ok(None) => panic!("publisher ended unexpectedly; events: {events:?}"),
            Err(_) => panic!("timeout waiting for recovery; events: {events:?}"),
        }
    }
    let _ = shutdown_tx.send(true);
    let stats = match tokio::time::timeout(Duration::from_secs(3), handle).await {
        Ok(Ok(Ok(stats))) => stats,
        Ok(Ok(Err(error))) => panic!("gateway run failed: {error}"),
        Ok(Err(join_error)) => panic!("gateway task panicked: {join_error}"),
        Err(_) => panic!("gateway did not stop"),
    };
    while let Ok(event) = subscriber.try_recv() {
        events.push(event);
    }

    assert_eq!(
        stats.gaps, 0,
        "the gap-free stream only broke because of the queue drop"
    );
    assert!(
        stats.queue_drops >= 1,
        "queue capacity 4 must have dropped at least one event"
    );
    assert!(
        stats.resyncs >= 1,
        "dropped delta must force a resynchronisation"
    );
    assert!(
        stats.snapshots >= 2,
        "initial snapshot + at least one recovery snapshot"
    );
    assert!(
        stats.deltas_applied >= 3,
        "deltas applied locally: {}",
        stats.deltas_applied
    );
    assert!(stats.connects == 1);

    // The downstream consumer saw a restorable snapshot and the post-recovery delta.
    assert!(recovered_snapshot);
    assert!(late_delta);
    let snapshots_in_events = snapshots(&events);
    assert!(
        snapshots_in_events
            .iter()
            .any(|snapshot| snapshot.sequence == Some(1020)),
        "recovery snapshot must be published"
    );
    let downstream = rebuild_downstream_book(&events, &instrument());
    assert!(downstream.is_usable());
    assert!(
        downstream.last_update_id() == Some(1021) || downstream.last_update_id() == Some(1002),
        "downstream book ends on either the pre-drop chain or the recovered chain, got {:?}",
        downstream.last_update_id()
    );
    if downstream.last_update_id() == Some(1021) {
        assert_eq!(downstream.best_bid().expect("bid").0.to_string(), "101.05");
        assert_eq!(downstream.best_ask().expect("ask").0.to_string(), "101.10");
    }
}

#[tokio::test]
async fn run_returns_immediately_when_shutdown_is_already_requested() {
    let config = BinanceUsdmConfig {
        rest_base_url: "http://127.0.0.1:1".to_owned(),
        ws_url: "ws://127.0.0.1:1".to_owned(),
        gateway: gateway_config(),
        ..BinanceUsdmConfig::default()
    };
    let (publisher, _subscriber) = bounded_event_queue(8).expect("queue");
    let gateway = BinanceMarketData::new(config).expect("gateway");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(true);
    let stats = tokio::time::timeout(Duration::from_secs(1), gateway.run(publisher, shutdown_rx))
        .await
        .expect("run must return promptly")
        .expect("shutdown is not an error");
    assert_eq!(stats, GatewayStats::default());
    drop(shutdown_tx);
}
