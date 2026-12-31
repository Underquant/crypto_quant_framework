use std::fs;
use std::path::{Path, PathBuf};

use quant_core::decimal_from_str;
use quant_events::{MarketEvent, TickSide};
use quant_gateway::{bounded_event_queue, GatewayError};
use quant_hyperliquid::{
    active_asset_ctx_to_funding, l2book_to_snapshot, normalize_perp_coin, parse_ws_message,
    rest_l2book_to_snapshot, trade_to_tick, unwrap_recorded_ws_line, HyperliquidMarketData,
    HyperliquidMeta, HyperliquidWsMessage, MessageContext,
};
use quant_orderbook::{L2OrderBook, SequencePolicy};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/p2/hyperliquid")
}

fn read_fixture(name: &str) -> String {
    let path = fixture_dir().join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

fn read_json(name: &str) -> Value {
    let text = read_fixture(name);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name} is not valid JSON: {error}"))
}

#[test]
fn rest_meta_matches_hyperliquid_meta() {
    let value = read_json("rest_meta.json");
    let meta = HyperliquidMeta::from_json(&value).expect("recorded meta parses");
    assert_eq!(meta.universe.len(), 235, "recorded universe size");

    let btc = meta.asset("BTC").expect("BTC is in the recorded universe");
    assert_eq!(btc.sz_decimals, 5);
    assert_eq!(btc.max_leverage, Some(40));
    assert_eq!(btc.only_isolated, None);
    assert!(!btc.is_hip3);
    assert_eq!(btc.dex_prefix, None);

    let eth = meta.asset("ETH").expect("ETH is in the recorded universe");
    assert_eq!(eth.sz_decimals, 4);
    assert_eq!(eth.max_leverage, Some(25));

    // Every recorded perp name normalizes and round-trips through the reverse lookup.
    for asset in &meta.universe {
        let symbol = normalize_perp_coin(&asset.name)
            .unwrap_or_else(|error| panic!("recorded coin {:?}: {error}", asset.name));
        assert_eq!(symbol.base, asset.name);
        assert_eq!(symbol.native_symbol, asset.name);
        assert_eq!(symbol.quote, "USD");
        assert_eq!(meta.coin_for_instrument(&symbol), Some(asset.name.as_str()));
    }
    // The universe is not trivially uniform: some assets carry onlyIsolated.
    assert!(
        meta.universe
            .iter()
            .any(|asset| asset.only_isolated == Some(true)),
        "expected at least one onlyIsolated asset in the recording"
    );
}

#[test]
fn rest_l2book_builds_valid_snapshot() {
    let value = read_json("rest_l2book_BTC.json");
    let symbol = normalize_perp_coin("BTC").expect("BTC");
    let snapshot = rest_l2book_to_snapshot(&value, &symbol, &MessageContext)
        .expect("recorded REST l2Book converts");
    assert_eq!(snapshot.symbol, symbol);
    assert!(snapshot.is_snapshot);
    assert_eq!(snapshot.sequence, None);
    assert_eq!(snapshot.bids.len(), 20, "official cap: 20 levels per side");
    assert_eq!(snapshot.asks.len(), 20, "official cap: 20 levels per side");
    snapshot.validate().expect("snapshot invariants");

    for pair in snapshot.bids.windows(2) {
        assert!(
            pair[0].price > pair[1].price,
            "bids must be strictly descending"
        );
    }
    for pair in snapshot.asks.windows(2) {
        assert!(
            pair[0].price < pair[1].price,
            "asks must be strictly ascending"
        );
    }
    let best_bid = snapshot.best_bid().expect("bids present");
    let best_ask = snapshot.best_ask().expect("asks present");
    assert!(best_bid.price < best_ask.price, "book must not be crossed");

    let recorded_time = value["time"].as_i64().expect("recorded time");
    assert_eq!(
        snapshot
            .timestamp
            .exchange_ts_ns
            .expect("exchange timestamp")
            .epoch_ms()
            .expect("ms precision"),
        recorded_time
    );

    // Levels mirror the recorded payload exactly (order, strings, quantities).
    let recorded_bids = value["levels"][0].as_array().expect("recorded bids");
    let recorded_asks = value["levels"][1].as_array().expect("recorded asks");
    assert_eq!(snapshot.bids.len(), recorded_bids.len());
    assert_eq!(snapshot.asks.len(), recorded_asks.len());
    for (converted, recorded) in snapshot.bids.iter().zip(recorded_bids) {
        assert_eq!(
            converted.price.to_string(),
            recorded["px"].as_str().expect("px")
        );
        assert_eq!(
            converted.quantity.to_string(),
            recorded["sz"].as_str().expect("sz")
        );
    }
    for (converted, recorded) in snapshot.asks.iter().zip(recorded_asks) {
        assert_eq!(
            converted.price.to_string(),
            recorded["px"].as_str().expect("px")
        );
        assert_eq!(
            converted.quantity.to_string(),
            recorded["sz"].as_str().expect("sz")
        );
    }

    // The snapshot replaces the local book wholesale under the Hyperliquid policy.
    let mut book =
        L2OrderBook::with_policy(symbol.clone(), SequencePolicy::HyperliquidSnapshotOnly);
    book.apply_snapshot(&snapshot).expect("snapshot applies");
    assert!(book.is_usable());
    assert_eq!(book.policy(), SequencePolicy::HyperliquidSnapshotOnly);
    assert_eq!(book.best_bid().expect("bid").0, best_bid.price);
    assert_eq!(book.best_ask().expect("ask").0, best_ask.price);
}

#[test]
fn rest_meta_and_asset_ctxs_are_aligned() {
    let value = read_json("rest_meta_and_asset_ctxs.json");
    let pair = value
        .as_array()
        .expect("metaAndAssetCtxs returns a two-element array");
    assert_eq!(pair.len(), 2);
    let meta = HyperliquidMeta::from_json(&pair[0]).expect("meta half parses");
    let ctxs = pair[1].as_array().expect("ctxs half is an array");
    assert_eq!(meta.universe.len(), 235);
    assert_eq!(ctxs.len(), meta.universe.len(), "ctxs align with universe");

    // Recorded index 0 is BTC; its context must decode as exact decimals.
    assert_eq!(meta.universe[0].name, "BTC");
    let btc_ctx = &ctxs[0];
    let funding = decimal_from_str(btc_ctx["funding"].as_str().expect("funding string"))
        .expect("funding decimal");
    let mark = decimal_from_str(btc_ctx["markPx"].as_str().expect("markPx string"))
        .expect("markPx decimal");
    let oracle = decimal_from_str(btc_ctx["oraclePx"].as_str().expect("oraclePx string"))
        .expect("oraclePx decimal");
    assert!(
        funding.abs() < rust_decimal::Decimal::ONE,
        "per-hour funding is a small rate"
    );
    assert!(mark.is_sign_positive() && !mark.is_zero());
    assert!(oracle.is_sign_positive() && !oracle.is_zero());

    // Every recorded context belongs to a listed asset and carries parseable prices.
    for (index, (asset, ctx)) in meta.universe.iter().zip(ctxs).enumerate() {
        assert!(
            ctx.get(asset.name.as_str()).is_none() && ctx.get("coin").is_none(),
            "ctxs[{index}] should be a bare context object"
        );
        let mark = ctx
            .get("markPx")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("ctxs[{index}] missing markPx"));
        let oracle = ctx
            .get("oraclePx")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("ctxs[{index}] missing oraclePx"));
        let funding = ctx
            .get("funding")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("ctxs[{index}] missing funding"));
        assert!(
            decimal_from_str(mark)
                .expect("markPx decimal")
                .is_sign_positive(),
            "ctxs[{index}] markPx must be positive"
        );
        assert!(
            decimal_from_str(oracle)
                .expect("oraclePx decimal")
                .is_sign_positive(),
            "ctxs[{index}] oraclePx must be positive"
        );
        decimal_from_str(funding).expect("funding decimal");
    }
}

struct WsFixtureSummary {
    lines: usize,
    subscription_responses: usize,
    subscription_types: Vec<String>,
    l2_books: usize,
    trade_messages: usize,
    trades: usize,
    active_asset_ctx: usize,
    pongs: usize,
    errors: usize,
    unknown: usize,
}

fn scan_ws_fixture() -> WsFixtureSummary {
    let text = read_fixture("ws_l2book_trades_ctx.jsonl");
    let symbol = normalize_perp_coin("BTC").expect("BTC");
    let mut summary = WsFixtureSummary {
        lines: 0,
        subscription_responses: 0,
        subscription_types: Vec::new(),
        l2_books: 0,
        trade_messages: 0,
        trades: 0,
        active_asset_ctx: 0,
        pongs: 0,
        errors: 0,
        unknown: 0,
    };
    let mut book =
        L2OrderBook::with_policy(symbol.clone(), SequencePolicy::HyperliquidSnapshotOnly);
    let mut last_snapshot = None;

    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        summary.lines += 1;
        let line_no = index + 1;
        let payload =
            unwrap_recorded_ws_line(line).unwrap_or_else(|error| panic!("line {line_no}: {error}"));
        let message = parse_ws_message(&payload.to_string())
            .unwrap_or_else(|error| panic!("line {line_no}: {error}"));
        match message {
            HyperliquidWsMessage::SubscriptionResponse {
                subscription_type,
                coin,
            } => {
                summary.subscription_responses += 1;
                assert_eq!(coin.as_deref(), Some("BTC"), "line {line_no} ack coin");
                summary.subscription_types.push(subscription_type);
            }
            HyperliquidWsMessage::L2Book(msg) => {
                summary.l2_books += 1;
                assert_eq!(msg.coin, "BTC");
                assert!(
                    msg.time_ms > 0,
                    "line {line_no}: l2Book time must be positive ms"
                );
                let snapshot = l2book_to_snapshot(&msg, &symbol, &MessageContext)
                    .unwrap_or_else(|error| panic!("line {line_no}: {error}"));
                snapshot.validate().expect("snapshot invariants");
                assert!(snapshot.is_snapshot);
                assert_eq!(snapshot.sequence, None, "l2Book has no sequence id");
                assert!(!snapshot.bids.is_empty() && !snapshot.asks.is_empty());
                assert!(snapshot.bids.len() <= 20 && snapshot.asks.len() <= 20);
                for pair in snapshot.bids.windows(2) {
                    assert!(
                        pair[0].price > pair[1].price,
                        "line {line_no}: bids descending"
                    );
                }
                for pair in snapshot.asks.windows(2) {
                    assert!(
                        pair[0].price < pair[1].price,
                        "line {line_no}: asks ascending"
                    );
                }
                let best_bid = snapshot.best_bid().expect("bid");
                let best_ask = snapshot.best_ask().expect("ask");
                assert!(
                    best_bid.price < best_ask.price,
                    "line {line_no}: not crossed"
                );
                assert_eq!(
                    snapshot
                        .timestamp
                        .exchange_ts_ns
                        .expect("exchange ts")
                        .epoch_ms()
                        .expect("ms"),
                    msg.time_ms
                );
                book.apply_snapshot(&snapshot)
                    .expect("snapshot replaces book");
                assert!(book.is_usable());
                last_snapshot = Some(snapshot);
            }
            HyperliquidWsMessage::Trades(trades) => {
                summary.trade_messages += 1;
                assert!(
                    !trades.is_empty(),
                    "line {line_no}: trades frame is never empty"
                );
                for trade in &trades {
                    let tick = trade_to_tick(trade, &symbol, &MessageContext)
                        .unwrap_or_else(|error| panic!("line {line_no}: {error}"));
                    let expected_side = match trade.side.as_str() {
                        "B" => TickSide::Buy,
                        "A" => TickSide::Sell,
                        other => panic!("line {line_no}: unexpected recorded side {other:?}"),
                    };
                    assert_eq!(tick.side, expected_side, "line {line_no}: side mapping");
                    assert_eq!(tick.trade_id, trade.tid.to_string());
                    assert!(tick.price.is_positive());
                    assert!(tick.quantity.is_positive());
                    assert_eq!(
                        tick.price.value(),
                        decimal_from_str(&trade.px).expect("trade px decimal")
                    );
                    MarketEvent::TradeTick(tick)
                        .validate()
                        .expect("trade valid");
                    summary.trades += 1;
                }
            }
            HyperliquidWsMessage::ActiveAssetCtx(msg) => {
                summary.active_asset_ctx += 1;
                assert_eq!(msg.coin, "BTC");
                let funding = active_asset_ctx_to_funding(&msg, &symbol, &MessageContext)
                    .unwrap_or_else(|error| panic!("line {line_no}: {error}"));
                assert!(!funding.is_settled, "activeAssetCtx funding is predicted");
                assert_eq!(funding.next_funding_time, None);
                assert_eq!(funding.timestamp.exchange_ts_ns, None);
                let recorded = msg.ctx.funding.as_deref().expect("recorded funding string");
                assert_eq!(
                    funding.funding_rate,
                    decimal_from_str(recorded).expect("funding decimal")
                );
                MarketEvent::FundingEvent(funding)
                    .validate()
                    .expect("funding valid");
            }
            HyperliquidWsMessage::Pong => summary.pongs += 1,
            HyperliquidWsMessage::Error(detail) => {
                summary.errors += 1;
                eprintln!("recorded error frame at line {line_no}: {detail}");
            }
            HyperliquidWsMessage::Unknown { channel } => {
                summary.unknown += 1;
                panic!("line {line_no}: unexpected channel {channel:?}");
            }
        }
    }

    // The final local book equals the last l2Book snapshot (whole-book replacement).
    let final_snapshot = last_snapshot.expect("recording contains at least one l2Book frame");
    let book_snapshot =
        book.snapshot(quant_events::EventTimestamps::capture_without_exchange_ts().expect("ts"));
    assert_eq!(book_snapshot.bids, final_snapshot.bids);
    assert_eq!(book_snapshot.asks, final_snapshot.asks);
    assert_eq!(book_snapshot.sequence, None);
    summary
}

#[test]
fn ws_fixture_channels_parse_and_convert() {
    let summary = scan_ws_fixture();

    assert_eq!(
        summary.lines,
        summary.subscription_responses
            + summary.l2_books
            + summary.trade_messages
            + summary.active_asset_ctx
            + summary.pongs
            + summary.errors,
        "every recorded line must be classified"
    );
    assert_eq!(summary.unknown, 0);
    assert_eq!(
        summary.errors, 0,
        "final re-recorded fixture must be the clean capture without error frames"
    );
    assert_eq!(summary.subscription_responses, 3);
    assert_eq!(
        summary.subscription_types,
        vec![
            "l2Book".to_owned(),
            "trades".to_owned(),
            "activeAssetCtx".to_owned()
        ],
        "one acknowledgement per subscription type"
    );
    assert!(
        summary.l2_books >= 1,
        "recording must contain l2Book frames"
    );
    assert!(
        summary.trade_messages >= 1,
        "recording must contain trades frames"
    );
    assert!(
        summary.trades >= summary.trade_messages,
        "each trades frame is an array of one or more trades"
    );
    assert!(
        summary.active_asset_ctx >= 1,
        "recording must contain activeAssetCtx frames"
    );
    assert!(
        summary.pongs >= 1,
        "recording must contain a heartbeat pong"
    );
}

#[test]
fn replay_fixture_dir_publishes_market_events_in_order() {
    let summary = scan_ws_fixture();
    let rest_snapshot = rest_l2book_to_snapshot(
        &read_json("rest_l2book_BTC.json"),
        &normalize_perp_coin("BTC").expect("BTC"),
        &MessageContext,
    )
    .expect("REST baseline snapshot");
    let rest_baseline_count = 1;
    let expected_snapshots = rest_baseline_count + summary.l2_books;
    let expected_trades = summary.trades;
    let expected_funding = summary.active_asset_ctx;

    let (publisher, mut subscriber) = bounded_event_queue(4096).expect("bounded queue");
    let stats = HyperliquidMarketData::replay_fixture_dir(&fixture_dir(), &publisher)
        .expect("fixture replay succeeds");

    assert_eq!(stats.snapshots, expected_snapshots);
    assert_eq!(stats.trades, expected_trades);
    assert_eq!(stats.funding, expected_funding);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.events, stats.snapshots + stats.trades + stats.funding);

    let mut events = Vec::new();
    while let Ok(event) = subscriber.try_recv() {
        events.push(event);
    }
    assert_eq!(events.len(), stats.events, "every replayed event is queued");

    let btc = normalize_perp_coin("BTC").expect("BTC");
    let mut snapshots = 0_usize;
    let mut ticks = 0_usize;
    let mut funding_events = 0_usize;
    for event in &events {
        event.validate().expect("replayed events are valid");
        match event {
            MarketEvent::OrderBookSnapshot(snapshot) => {
                snapshots += 1;
                assert_eq!(snapshot.symbol, btc);
                assert!(snapshot.is_snapshot);
                assert_eq!(snapshot.sequence, None);
                assert!(!snapshot.bids.is_empty() && !snapshot.asks.is_empty());
                assert!(snapshot.bids.windows(2).all(|w| w[0].price > w[1].price));
                assert!(snapshot.asks.windows(2).all(|w| w[0].price < w[1].price));
                assert!(
                    snapshot.best_bid().expect("bid").price
                        < snapshot.best_ask().expect("ask").price
                );
            }
            MarketEvent::TradeTick(tick) => {
                ticks += 1;
                assert_eq!(tick.symbol, btc);
                assert!(tick.price.is_positive());
                assert!(tick.quantity.is_positive());
                assert!(matches!(tick.side, TickSide::Buy | TickSide::Sell));
            }
            MarketEvent::FundingEvent(funding) => {
                funding_events += 1;
                assert_eq!(funding.symbol, btc);
                assert!(!funding.is_settled);
                assert_eq!(funding.next_funding_time, None);
            }
            MarketEvent::ConnectionState(_) => {
                panic!("replay publishes market events only, no connection state")
            }
            other => panic!("unexpected replayed event: {other:?}"),
        }
    }
    assert_eq!(snapshots, expected_snapshots);
    assert_eq!(ticks, expected_trades);
    assert_eq!(funding_events, expected_funding);

    // The first event is the REST baseline; the first WS l2Book replaces it.
    match &events[0] {
        MarketEvent::OrderBookSnapshot(first) => {
            assert_eq!(first.symbol, rest_snapshot.symbol);
            assert_eq!(first.bids, rest_snapshot.bids);
            assert_eq!(first.asks, rest_snapshot.asks);
            assert_eq!(first.sequence, None);
            assert!(first.is_snapshot);
            assert_eq!(
                first.timestamp.exchange_ts_ns, rest_snapshot.timestamp.exchange_ts_ns,
                "baseline event carries the recorded REST exchange time"
            );
            assert!(
                first.timestamp.receive_ts_ns >= rest_snapshot.timestamp.receive_ts_ns,
                "local capture clock advances monotonically across the replay"
            );
        }
        other => panic!("first replayed event must be the REST baseline, got {other:?}"),
    }
    match &events[1] {
        MarketEvent::OrderBookSnapshot(second) => {
            assert!(
                second.timestamp.exchange_ts_ns.expect("ws exchange ts")
                    != rest_snapshot
                        .timestamp
                        .exchange_ts_ns
                        .expect("rest exchange ts"),
                "second snapshot must come from a recorded l2Book frame"
            );
            let mut book =
                L2OrderBook::with_policy(btc.clone(), SequencePolicy::HyperliquidSnapshotOnly);
            book.apply_snapshot(&rest_snapshot)
                .expect("baseline applies");
            book.apply_snapshot(second)
                .expect("live snapshot replaces baseline");
            let merged = book.snapshot(
                quant_events::EventTimestamps::capture_without_exchange_ts().expect("ts"),
            );
            assert_eq!(
                merged.bids, second.bids,
                "baseline levels must not survive replacement"
            );
            assert_eq!(merged.asks, second.asks);
        }
        other => panic!("second replayed event must be a websocket snapshot, got {other:?}"),
    }
}

#[test]
fn replay_counts_queue_drops_as_errors_without_blocking() {
    let (publisher, mut subscriber) = bounded_event_queue(1).expect("capacity-1 queue");
    let stats = HyperliquidMarketData::replay_fixture_dir(&fixture_dir(), &publisher)
        .expect("replay still completes with a tiny queue");
    assert_eq!(stats.events, 1, "only the first event fits the queue");
    assert!(subscriber.try_recv().is_ok());
    assert!(subscriber.try_recv().is_err());
    let produced = stats.snapshots + stats.trades + stats.funding;
    assert!(produced > 1);
    assert_eq!(
        stats.errors,
        produced - stats.events,
        "every queued-full drop is counted as an error"
    );
}

#[test]
fn replay_rejects_missing_fixture_directory() {
    let (publisher, _subscriber) = bounded_event_queue(8).expect("queue");
    let error = HyperliquidMarketData::replay_fixture_dir(
        Path::new("/definitely/not/a/fixture/dir"),
        &publisher,
    )
    .expect_err("missing directory must fail");
    assert!(matches!(error, GatewayError::Transport(_)));

    let empty_dir = std::env::temp_dir().join("quant-hyperliquid-empty-fixture-dir");
    fs::create_dir_all(&empty_dir).expect("create temp dir");
    let error = HyperliquidMarketData::replay_fixture_dir(&empty_dir, &publisher)
        .expect_err("directory without fixture files must fail");
    assert!(matches!(error, GatewayError::Config(_)));
    let _ = fs::remove_dir(&empty_dir);
}

#[test]
fn error_frame_in_recorded_envelope_is_recognized() {
    // Even if a future recording captures an error frame, it must classify as
    // HyperliquidWsMessage::Error rather than a parse failure.
    let line = r#"{"recv_ts_ns":1798722712078084000,"msg":{"channel":"error","data":"Error parsing JSON into valid websocket request"}}"#;
    let payload = unwrap_recorded_ws_line(line).expect("recorded line unwraps");
    let message = parse_ws_message(&payload.to_string()).expect("error frame parses");
    match message {
        HyperliquidWsMessage::Error(detail) => {
            assert!(detail.contains("Error parsing JSON"), "detail: {detail}");
        }
        other => panic!("expected Error, got {other:?}"),
    }
}
