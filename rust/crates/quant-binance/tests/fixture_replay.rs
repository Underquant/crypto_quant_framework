//! Fixture replay tests against the recorded Binance USD-M public market data
//! in `fixtures/p2/binance_usdm`.
//!
//! Every assertion is derived from the recorded data (JSON fields, sequence
//! numbers) rather than hard-coded prices or timestamps, and the main paths are
//! real end-to-end assertions: official `U`/`u`/`pu` synchronisation, replay
//! through the bounded queue, and reconstruction of a tradable book downstream.

use std::collections::HashMap;
use std::path::PathBuf;

use quant_binance::{
    depth_snapshot_from_rest, depth_to_delta, parse_ws_message, trade_to_tick, BinanceMarketData,
    BinanceWsMessage, DepthSynchronizer, MessageContext, SymbolIndex, SyncEvent, SyncState,
};
use quant_core::{decimal_from_str, MarketType, TimestampNs};
use quant_events::{MarketEvent, TickSide};
use quant_gateway::{bounded_event_queue, EventPublisher};
use quant_orderbook::{ApplyOutcome, L2OrderBook};
use rust_decimal::Decimal;
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/p2/binance_usdm")
}

fn load_json(path: &std::path::Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("invalid JSON in {}: {error}", path.display()))
}

fn load_ws_records() -> Vec<Value> {
    let path = fixture_dir().join("ws_stream.jsonl");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line).unwrap_or_else(|error| {
            panic!("{}:{} invalid JSON: {error}", path.display(), index + 1)
        });
        records.push(record);
    }
    assert!(!records.is_empty(), "ws_stream.jsonl must contain frames");
    records
}

/// Extract the event object from a recorder line (`{"recv_ts_ns", "msg": ...}`),
/// unwrapping a combined-stream `data` envelope when present.
fn data_of(record: &Value) -> &Value {
    let frame = record.get("msg").unwrap_or(record);
    frame.get("data").unwrap_or(frame)
}

fn event_type(data: &Value) -> &str {
    data.get("e").and_then(Value::as_str).unwrap_or_default()
}

fn recv_ts_ns(record: &Value) -> i64 {
    record
        .get("recv_ts_ns")
        .and_then(Value::as_i64)
        .expect("recorded frame must carry recv_ts_ns")
}

fn context_for(record: &Value) -> MessageContext {
    let receive = TimestampNs::from_epoch_ns(i128::from(recv_ts_ns(record)));
    MessageContext {
        receive_ts_ns: receive,
        processing_ts_ns: receive,
        monotonic_ns: 0,
    }
}

fn ctx_fixed() -> MessageContext {
    let receive = TimestampNs::from_epoch_ms(1_700_000_000_000).expect("valid ts");
    MessageContext {
        receive_ts_ns: receive,
        processing_ts_ns: receive,
        monotonic_ns: 0,
    }
}

fn decimal(value: &Value) -> Decimal {
    decimal_from_str(value.as_str().expect("decimal string")).expect("exact decimal")
}

fn u64_field(data: &Value, key: &str) -> u64 {
    data.get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("missing unsigned integer field `{key}`"))
}

fn i64_field(data: &Value, key: &str) -> i64 {
    data.get(key)
        .and_then(Value::as_i64)
        .unwrap_or_else(|| panic!("missing integer field `{key}`"))
}

/// Expected facts derived directly from the raw recorded JSON.
struct RecordedFacts {
    baseline: u64,
    depth_total: usize,
    dropped: usize,
    kept: usize,
    trade_like: usize,
    book_tickers: usize,
    mark_prices: usize,
    first_kept_u: u64,
    last_depth_u: u64,
    trade_ids: HashMap<String, (Decimal, Decimal, i64, bool)>,
    funding_oracle: Vec<(Decimal, i64, i64)>,
}

fn derive_facts(records: &[Value], baseline: u64) -> RecordedFacts {
    let mut depth_total = 0;
    let mut dropped = 0;
    let mut kept = 0;
    let mut trade_like = 0;
    let mut book_tickers = 0;
    let mut mark_prices = 0;
    let mut first_kept_u = None;
    let mut last_depth_u = 0;
    let mut trade_ids = HashMap::new();
    let mut funding_oracle = Vec::new();

    for record in records {
        let data = data_of(record);
        match event_type(data) {
            "depthUpdate" => {
                depth_total += 1;
                let u = u64_field(data, "u");
                last_depth_u = u;
                if u <= baseline {
                    dropped += 1;
                } else {
                    kept += 1;
                    first_kept_u.get_or_insert(u64_field(data, "U"));
                }
            }
            "trade" | "aggTrade" => {
                trade_like += 1;
                let id_key = if event_type(data) == "aggTrade" {
                    "a"
                } else {
                    "t"
                };
                let id = u64_field(data, id_key).to_string();
                let price = decimal(data.get("p").expect("price"));
                let quantity = decimal(data.get("q").expect("quantity"));
                let trade_time = data
                    .get("T")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| i64_field(data, "E"));
                let maker = data
                    .get("m")
                    .and_then(Value::as_bool)
                    .expect("trade must carry boolean m");
                trade_ids.insert(id, (price, quantity, trade_time, maker));
            }
            "bookTicker" => book_tickers += 1,
            "markPriceUpdate" => {
                mark_prices += 1;
                funding_oracle.push((
                    decimal(data.get("r").expect("funding rate")),
                    i64_field(data, "T"),
                    i64_field(data, "E"),
                ));
            }
            _ => {}
        }
    }

    RecordedFacts {
        baseline,
        depth_total,
        dropped,
        kept,
        trade_like,
        book_tickers,
        mark_prices,
        first_kept_u: first_kept_u.expect("fixture must contain depth events after the snapshot"),
        last_depth_u,
        trade_ids,
        funding_oracle,
    }
}

fn load_depth_deltas(
    records: &[Value],
    instrument: &quant_core::InstrumentId,
) -> Vec<quant_events::OrderBookDelta> {
    let mut deltas = Vec::new();
    for record in records {
        let data = data_of(record);
        if event_type(data) != "depthUpdate" {
            continue;
        }
        let frame = record.get("msg").unwrap_or(record);
        let message = parse_ws_message(&frame.to_string())
            .unwrap_or_else(|error| panic!("depth frame must parse: {error}"));
        let BinanceWsMessage::Depth(event) = message else {
            panic!("expected a depthUpdate message");
        };
        let delta = depth_to_delta(&event, instrument, &context_for(record))
            .unwrap_or_else(|error| panic!("depth delta must convert: {error}"));
        deltas.push(delta);
    }
    deltas
}

fn assert_tradable_book(book: &L2OrderBook, snapshot_mid: Option<Decimal>) {
    assert!(
        book.is_usable(),
        "book must be usable after synchronisation"
    );
    let (best_bid, bid_qty) = book.best_bid().expect("book has a best bid");
    let (best_ask, ask_qty) = book.best_ask().expect("book has a best ask");
    assert!(best_bid.is_positive(), "best bid must be positive");
    assert!(best_ask.is_positive(), "best ask must be positive");
    assert!(
        best_bid < best_ask,
        "best bid {best_bid} must be below best ask {best_ask}"
    );
    assert!(bid_qty.is_positive() && ask_qty.is_positive());
    let mid = book
        .mid_price()
        .expect("mid price computation")
        .expect("usable book has mid");
    let spread = book
        .spread()
        .expect("spread computation")
        .expect("usable book has spread");
    assert!(mid > Decimal::ZERO, "mid must be positive");
    assert!(spread > Decimal::ZERO, "spread must be positive");
    assert!(
        spread < mid,
        "spread {spread} must be small relative to mid {mid}"
    );
    if let Some(reference_mid) = snapshot_mid {
        let tolerance = reference_mid * Decimal::new(2, 1); // +/-20% around the REST snapshot mid
        let diff = (mid - reference_mid).abs();
        assert!(
            diff <= tolerance,
            "book mid {mid} drifted more than 20% from REST snapshot mid {reference_mid}"
        );
    }
}

#[test]
fn exchange_info_indexes_btcusdt_perpetual_with_filters() {
    let json = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&json).expect("exchangeInfo must parse");
    assert!(
        index.len() > 1,
        "expected many trading perpetuals, got {}",
        index.len()
    );
    let btc = index
        .instrument("BTCUSDT")
        .expect("BTCUSDT must be indexed");
    assert_eq!(btc.venue.as_str(), "binance");
    assert_eq!(btc.base, "BTC");
    assert_eq!(btc.quote, "USDT");
    assert_eq!(btc.native_symbol, "BTCUSDT");
    assert_eq!(btc.market_type, MarketType::LinearPerpetual);
    assert!(index.symbols().iter().any(|symbol| symbol == "BTCUSDT"));
    let filters = index.filters("BTCUSDT").expect("BTCUSDT filters");
    let tick = filters.tick_size.expect("PRICE_FILTER.tickSize");
    let step = filters.step_size.expect("LOT_SIZE.stepSize");
    let notional = filters.min_notional.expect("MIN_NOTIONAL.notional");
    assert!(tick > Decimal::ZERO && step > Decimal::ZERO && notional > Decimal::ZERO);
    // Every indexed symbol is a trading linear perpetual on Binance.
    for (native, instrument) in index.iter() {
        assert_eq!(
            instrument.market_type,
            MarketType::LinearPerpetual,
            "{native}"
        );
        assert_eq!(instrument.venue.as_str(), "binance", "{native}");
        assert_eq!(instrument.native_symbol, *native);
    }
    // Non-trading or non-perpetual entries from the raw document are excluded.
    let raw_perps = json["symbols"]
        .as_array()
        .expect("symbols array")
        .iter()
        .filter(|entry| entry["contractType"] == "PERPETUAL")
        .filter(|entry| entry["status"] == "TRADING")
        .count();
    assert_eq!(index.len(), raw_perps);
}

#[test]
fn recorded_stream_satisfies_official_snapshot_and_pu_rules() {
    let records = load_ws_records();
    let rest = load_json(&fixture_dir().join("rest_depth_BTCUSDT.json"));
    let baseline = u64_field(&rest, "lastUpdateId");
    let facts = derive_facts(&records, baseline);

    assert_eq!(
        facts.baseline, baseline,
        "derived facts must echo the snapshot baseline"
    );
    assert!(
        facts.depth_total > 0,
        "fixture must contain depthUpdate events"
    );
    assert!(
        facts.kept > 0,
        "fixture must contain depth events after the snapshot baseline"
    );
    assert_eq!(facts.dropped + facts.kept, facts.depth_total);

    // Restrict to depth data for the sequence assertions.
    let depth: Vec<&Value> = records
        .iter()
        .map(data_of)
        .filter(|data| event_type(data) == "depthUpdate")
        .collect();

    // The snapshot baseline was captured mid-stream: events with u <= lastUpdateId form a prefix.
    for (index, data) in depth.iter().enumerate() {
        let u = u64_field(data, "u");
        if index < facts.dropped {
            assert!(
                u <= baseline,
                "depth event {index} has u={u} > lastUpdateId={baseline}"
            );
        } else {
            assert!(
                u > baseline,
                "depth event {index} has u={u} <= lastUpdateId={baseline}"
            );
        }
    }

    // Official rule: first event after the snapshot satisfies U <= lastUpdateId + 1 <= u.
    let first_kept = depth[facts.dropped];
    let first_u = u64_field(first_kept, "U");
    let first_final = u64_field(first_kept, "u");
    assert_eq!(first_u, facts.first_kept_u);
    let next_after_baseline = baseline + 1;
    assert!(
        first_u <= next_after_baseline && next_after_baseline <= first_final,
        "first kept event U={first_u} u={first_final} lastUpdateId={baseline} violates U <= lastUpdateId+1 <= u"
    );

    // Every later event chains pu == previous u.
    for pair in depth[facts.dropped..].windows(2) {
        let previous = pair[0];
        let current = pair[1];
        assert_eq!(
            u64_field(current, "pu"),
            u64_field(previous, "u"),
            "pu chain break after u={}",
            u64_field(previous, "u")
        );
        assert!(u64_field(current, "u") > u64_field(previous, "u"));
    }
    assert_eq!(
        u64_field(depth.last().expect("last depth event"), "u"),
        facts.last_depth_u
    );
    assert!(facts.last_depth_u > baseline);
}

#[test]
fn synchroniser_buffers_real_deltas_then_applies_whole_recorded_chain() {
    let records = load_ws_records();
    let rest = load_json(&fixture_dir().join("rest_depth_BTCUSDT.json"));
    let baseline = u64_field(&rest, "lastUpdateId");
    let facts = derive_facts(&records, baseline);
    let exchange_info = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&exchange_info).expect("exchangeInfo");
    let instrument = index.instrument("BTCUSDT").expect("BTCUSDT").clone();

    let deltas = load_depth_deltas(&records, &instrument);
    assert_eq!(deltas.len(), facts.depth_total);

    let mut sync = DepthSynchronizer::new(instrument.clone(), deltas.len() + 16);
    assert_eq!(sync.state(), SyncState::Uninitialized);
    for delta in &deltas {
        let outcome = sync
            .on_delta(delta.clone())
            .expect("buffering accepts valid deltas");
        assert_eq!(
            outcome,
            SyncEvent::Buffered,
            "all pre-snapshot deltas must be buffered"
        );
    }
    assert_eq!(sync.state(), SyncState::Buffering);
    assert_eq!(sync.buffered_len(), facts.depth_total);
    assert!(!sync.book().is_usable());

    let snapshot = depth_snapshot_from_rest(&rest, &instrument, &ctx_fixed())
        .expect("recorded REST depth snapshot must parse");
    assert_eq!(snapshot.sequence, Some(baseline));
    assert!(snapshot.is_snapshot);
    // Levels are sorted best-first and positive.
    for pair in snapshot.bids.windows(2) {
        assert!(pair[0].price > pair[1].price);
    }
    for pair in snapshot.asks.windows(2) {
        assert!(pair[0].price < pair[1].price);
    }
    let snapshot_bid = snapshot.best_bid().expect("snapshot bid").price;
    let snapshot_ask = snapshot.best_ask().expect("snapshot ask").price;
    assert!(snapshot_bid < snapshot_ask);
    let snapshot_mid = (snapshot_bid.value() + snapshot_ask.value()) / Decimal::from(2);

    let event = sync
        .on_snapshot(snapshot)
        .expect("snapshot must be accepted");
    let SyncEvent::Synced {
        snapshot: baseline_snapshot,
        applied,
        dropped_buffered,
    } = event
    else {
        panic!("expected Synced, got {event:?}");
    };
    assert_eq!(baseline_snapshot.sequence, Some(baseline));
    assert_eq!(
        dropped_buffered, facts.dropped,
        "u <= lastUpdateId events must be dropped"
    );
    assert_eq!(
        applied.len(),
        facts.kept,
        "all later deltas must be applied in order"
    );
    assert_eq!(sync.state(), SyncState::Synced);
    assert!(!sync.requires_resnapshot());
    assert_eq!(sync.buffered_len(), 0);

    // Applied chain: first event follows the official rule and every later one links via pu.
    assert_eq!(applied[0].first_update_id, facts.first_kept_u);
    assert!(applied[0].first_update_id <= baseline + 1);
    assert!(baseline < applied[0].last_update_id);
    // USD-M continuity is governed by `pu` only: on the live feed `U` may jump
    // far beyond the previous `u` while no update in between was ever published.
    for pair in applied.windows(2) {
        assert_eq!(pair[1].prev_update_id, pair[0].last_update_id);
        assert!(pair[1].first_update_id <= pair[1].last_update_id);
        assert!(pair[1].last_update_id > pair[0].last_update_id);
        assert!(pair[1].first_update_id > pair[0].first_update_id);
    }
    assert_eq!(
        applied
            .last()
            .expect("at least one applied delta")
            .last_update_id,
        facts.last_depth_u
    );
    assert_eq!(sync.book().last_update_id(), Some(facts.last_depth_u));

    // Exporting the book produces a valid snapshot whose sequence is the last applied u.
    let exported = sync
        .book()
        .snapshot(ctx_fixed().timestamps(1_700_000_000_000).expect("ts"));
    exported
        .validate()
        .expect("exported snapshot must validate");
    assert_eq!(exported.sequence, Some(facts.last_depth_u));
    assert_eq!(exported.symbol, instrument);

    assert_tradable_book(sync.book(), Some(snapshot_mid));
}

#[test]
fn streaming_delta_by_delta_sync_matches_batched_sync_on_real_data() {
    let records = load_ws_records();
    let rest = load_json(&fixture_dir().join("rest_depth_BTCUSDT.json"));
    let baseline = u64_field(&rest, "lastUpdateId");
    let facts = derive_facts(&records, baseline);
    let exchange_info = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&exchange_info).expect("exchangeInfo");
    let instrument = index.instrument("BTCUSDT").expect("BTCUSDT").clone();
    let deltas = load_depth_deltas(&records, &instrument);
    let snapshot = depth_snapshot_from_rest(&rest, &instrument, &ctx_fixed()).expect("snapshot");

    // Stream 3 deltas into the buffer, then deliver the snapshot: only stale ones are dropped.
    let mut sync = DepthSynchronizer::new(instrument.clone(), 32);
    let preload = 3.min(deltas.len());
    for delta in &deltas[..preload] {
        assert_eq!(
            sync.on_delta(delta.clone()).expect("buffer"),
            SyncEvent::Buffered
        );
    }
    let event = sync.on_snapshot(snapshot).expect("snapshot");
    let SyncEvent::Synced {
        applied,
        dropped_buffered,
        ..
    } = event
    else {
        panic!("expected Synced, got {event:?}");
    };
    assert_eq!(
        dropped_buffered, preload,
        "all preloaded deltas precede the snapshot baseline"
    );
    assert!(
        applied.is_empty(),
        "no preloaded delta survives the baseline drop"
    );

    // Feed the remaining recorded deltas one by one, exactly like a live stream.
    let mut stale = 0_usize;
    let mut live_applied = 0_usize;
    for (offset, delta) in deltas[preload..].iter().enumerate() {
        match sync.on_delta(delta.clone()).expect("live delta") {
            SyncEvent::Stale => stale += 1,
            SyncEvent::Applied(returned) => {
                assert_eq!(&returned, delta, "applied delta must be returned unchanged");
                live_applied += 1;
            }
            other => panic!(
                "unexpected live outcome at index {}: {other:?}",
                preload + offset
            ),
        }
    }
    assert_eq!(
        stale,
        facts.dropped - preload,
        "only u <= lastUpdateId events are stale"
    );
    assert_eq!(live_applied, facts.kept);
    assert_eq!(sync.state(), SyncState::Synced);
    assert!(!sync.requires_resnapshot());
    assert_eq!(sync.book().last_update_id(), Some(facts.last_depth_u));
    assert_tradable_book(sync.book(), None);
}

#[test]
fn stale_snapshot_is_rejected_and_real_snapshot_recovers_the_real_stream() {
    let records = load_ws_records();
    let rest = load_json(&fixture_dir().join("rest_depth_BTCUSDT.json"));
    let baseline = u64_field(&rest, "lastUpdateId");
    let facts = derive_facts(&records, baseline);
    let exchange_info = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&exchange_info).expect("exchangeInfo");
    let instrument = index.instrument("BTCUSDT").expect("BTCUSDT").clone();
    let deltas = load_depth_deltas(&records, &instrument);
    let real_snapshot =
        depth_snapshot_from_rest(&rest, &instrument, &ctx_fixed()).expect("snapshot");

    let mut sync = DepthSynchronizer::new(instrument.clone(), deltas.len() + 16);
    for delta in &deltas {
        assert_eq!(
            sync.on_delta(delta.clone()).expect("buffer"),
            SyncEvent::Buffered
        );
    }

    // A snapshot whose lastUpdateId predates every buffered event cannot seed the book.
    let mut stale = real_snapshot.clone();
    stale.sequence = Some(0);
    let event = sync
        .on_snapshot(stale)
        .expect("stale snapshot is a normal outcome");
    let SyncEvent::ResyncRequired { reason } = event else {
        panic!("expected ResyncRequired for an outdated snapshot, got {event:?}");
    };
    assert!(
        reason.contains("older than the buffered stream"),
        "reason: {reason}"
    );
    assert!(sync.requires_resnapshot());
    assert_eq!(sync.state(), SyncState::ResyncRequired);
    assert!(
        !sync.book().is_usable(),
        "invalidated book must not be usable"
    );
    assert_eq!(
        sync.buffered_len(),
        deltas.len(),
        "buffered deltas survive a rejected snapshot"
    );

    // The fresh recorded snapshot recovers the same buffered stream.
    let event = sync.on_snapshot(real_snapshot).expect("fresh snapshot");
    let SyncEvent::Synced {
        applied,
        dropped_buffered,
        ..
    } = event
    else {
        panic!("expected Synced after fresh snapshot, got {event:?}");
    };
    assert_eq!(dropped_buffered, facts.dropped);
    assert_eq!(applied.len(), facts.kept);
    assert_eq!(sync.state(), SyncState::Synced);
    assert_tradable_book(sync.book(), None);
}

#[test]
fn replay_fixture_dir_publishes_reconstructable_events() {
    let records = load_ws_records();
    let rest = load_json(&fixture_dir().join("rest_depth_BTCUSDT.json"));
    let baseline = u64_field(&rest, "lastUpdateId");
    let facts = derive_facts(&records, baseline);
    let exchange_info = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&exchange_info).expect("exchangeInfo");
    let instrument = index.instrument("BTCUSDT").expect("BTCUSDT").clone();

    let (publisher, mut subscriber) = bounded_event_queue(4_096).expect("queue");
    let stats = BinanceMarketData::replay_fixture_dir(&fixture_dir(), &publisher)
        .expect("fixture replay must succeed");
    drop(publisher);

    let mut events = Vec::new();
    while let Ok(event) = subscriber.try_recv() {
        events.push(event);
    }

    assert_eq!(
        stats.queue_drops, 0,
        "4k queue must hold the recorded fixture"
    );
    assert_eq!(stats.protocol_errors, 0, "every recorded frame must decode");
    assert_eq!(stats.gaps, 0, "recorded chain has no sequence gaps");
    assert_eq!(
        stats.resyncs, 0,
        "aligned snapshot must sync without resync"
    );
    assert_eq!(stats.snapshots, 1);
    assert_eq!(stats.deltas, facts.kept);
    assert_eq!(stats.trades, facts.trade_like);
    assert_eq!(stats.funding, facts.mark_prices);
    assert_eq!(stats.book_tickers, facts.book_tickers);
    assert_eq!(stats.events, events.len());
    assert_eq!(
        stats.events,
        stats.snapshots + stats.deltas + stats.trades + stats.funding + stats.gaps
    );

    // Reconstruct the book exactly as a downstream consumer would.
    let mut downstream = L2OrderBook::new(instrument.clone());
    let mut snapshots = 0_usize;
    let mut deltas = 0_usize;
    let mut trades = Vec::new();
    let mut funding = Vec::new();
    let mut gaps = 0_usize;
    for event in &events {
        match event {
            MarketEvent::OrderBookSnapshot(snapshot) => {
                snapshots += 1;
                assert_eq!(snapshot.sequence, Some(baseline));
                assert_eq!(snapshot.symbol, instrument);
                assert!(snapshot.is_snapshot);
                snapshot.validate().expect("published snapshot validates");
                downstream
                    .apply_snapshot(snapshot)
                    .expect("snapshot applies");
            }
            MarketEvent::OrderBookDelta(delta) => {
                deltas += 1;
                assert_eq!(delta.symbol, instrument);
                delta.validate().expect("published delta validates");
                let outcome = downstream.apply_delta(delta).expect("delta applies");
                assert_eq!(
                    outcome,
                    ApplyOutcome::Applied,
                    "every published delta must apply cleanly downstream"
                );
            }
            MarketEvent::TradeTick(tick) => trades.push(tick.clone()),
            MarketEvent::FundingEvent(event) => funding.push(event.clone()),
            MarketEvent::Gap(_) => gaps += 1,
            other => panic!("unexpected event kind in fixture replay: {other:?}"),
        }
    }
    assert_eq!(snapshots, 1);
    assert_eq!(deltas, facts.kept);
    assert_eq!(gaps, 0);
    assert_eq!(trades.len(), facts.trade_like);
    assert_eq!(funding.len(), facts.mark_prices);

    // First delta after the snapshot satisfies the official rule relative to the baseline.
    let first_delta = events
        .iter()
        .find_map(|event| match event {
            MarketEvent::OrderBookDelta(delta) => Some(delta),
            _ => None,
        })
        .expect("replay publishes order book deltas");
    assert_eq!(first_delta.first_update_id, facts.first_kept_u);
    assert!(first_delta.first_update_id <= baseline + 1);
    assert!(baseline < first_delta.last_update_id);

    // Downstream book equals the fully synchronised recorded chain.
    assert_eq!(downstream.last_update_id(), Some(facts.last_depth_u));
    assert_tradable_book(&downstream, None);

    // Trade ticks match the raw recorded trade/aggTrade fields (oracle derived from JSON).
    assert_eq!(trades.len(), facts.trade_ids.len());
    for tick in &trades {
        let (price, quantity, trade_time_ms, maker) = facts
            .trade_ids
            .get(&tick.trade_id)
            .unwrap_or_else(|| panic!("unexpected trade_id {}", tick.trade_id));
        assert_eq!(tick.price.value(), *price);
        assert_eq!(tick.quantity.value(), *quantity);
        assert_eq!(tick.symbol, instrument);
        let expected_side = if *maker {
            TickSide::Sell
        } else {
            TickSide::Buy
        };
        assert_eq!(
            tick.side, expected_side,
            "m={maker} must map to {expected_side:?}"
        );
        assert_eq!(
            tick.timestamp
                .exchange_ts_ns
                .expect("trade tick exchange ts")
                .epoch_ms()
                .expect("exact ms"),
            *trade_time_ms
        );
        tick.timestamp.validate().expect("trade tick timestamps");
    }

    // Funding events from markPriceUpdate (none in fixtures without the market stream).
    assert_eq!(funding.len(), facts.funding_oracle.len());
    for (event, (expected_rate, next_funding_ms, event_ms)) in
        funding.iter().zip(facts.funding_oracle.iter())
    {
        assert_eq!(event.funding_rate, *expected_rate);
        assert!(!event.is_settled, "live mark-price funding is unsettled");
        assert_eq!(
            event
                .next_funding_time
                .expect("next funding")
                .epoch_ms()
                .expect("ms"),
            *next_funding_ms
        );
        assert_eq!(
            event
                .timestamp
                .exchange_ts_ns
                .expect("exchange ts")
                .epoch_ms()
                .expect("ms"),
            *event_ms
        );
    }
}

#[test]
fn recorded_trade_and_book_ticker_frames_decode_to_typed_payloads() {
    let records = load_ws_records();
    let exchange_info = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&exchange_info).expect("exchangeInfo");
    let instrument = index.instrument("BTCUSDT").expect("BTCUSDT").clone();
    let facts = derive_facts(
        &records,
        u64_field(
            &load_json(&fixture_dir().join("rest_depth_BTCUSDT.json")),
            "lastUpdateId",
        ),
    );

    let mut trade_frames = 0_usize;
    let mut ticker_frames = 0_usize;
    for record in &records {
        let data = data_of(record);
        let frame = record.get("msg").unwrap_or(record).to_string();
        match event_type(data) {
            "trade" | "aggTrade" => {
                trade_frames += 1;
                let BinanceWsMessage::Trade(payload) =
                    parse_ws_message(&frame).expect("trade frame parses")
                else {
                    panic!("expected Trade payload");
                };
                let is_agg = event_type(data) == "aggTrade";
                assert_eq!(payload.is_agg_trade, is_agg);
                assert_eq!(payload.event_type, event_type(data));
                assert_eq!(payload.symbol, "BTCUSDT");
                let id_key = if is_agg { "a" } else { "t" };
                assert_eq!(payload.trade_id, u64_field(data, id_key).to_string());
                assert_eq!(payload.is_buyer_maker, data["m"].as_bool().expect("m"));
                assert_eq!(payload.price, data["p"].as_str().expect("p"));
                assert_eq!(payload.quantity, data["q"].as_str().expect("q"));
                let tick = trade_to_tick(&payload, &instrument, &context_for(record))
                    .expect("trade converts to tick");
                let expected_side = if payload.is_buyer_maker {
                    TickSide::Sell
                } else {
                    TickSide::Buy
                };
                assert_eq!(tick.side, expected_side);
                assert!(tick.price.is_positive());
                assert!(!tick.quantity.is_negative());
            }
            "bookTicker" => {
                ticker_frames += 1;
                let BinanceWsMessage::BookTicker(payload) =
                    parse_ws_message(&frame).expect("bookTicker frame parses")
                else {
                    panic!("expected BookTicker payload");
                };
                assert_eq!(payload.symbol, "BTCUSDT");
                assert_eq!(payload.best_bid_price, data["b"].as_str().expect("b"));
                assert_eq!(payload.best_bid_qty, data["B"].as_str().expect("B"));
                assert_eq!(payload.best_ask_price, data["a"].as_str().expect("a"));
                assert_eq!(payload.best_ask_qty, data["A"].as_str().expect("A"));
                let bid = decimal(&data["b"]);
                let ask = decimal(&data["a"]);
                assert!(bid < ask, "bookTicker bid {bid} must be below ask {ask}");
                assert!(decimal(&data["B"]) > Decimal::ZERO);
                assert!(decimal(&data["A"]) > Decimal::ZERO);
                assert_eq!(payload.update_id, data.get("u").and_then(Value::as_u64));
            }
            _ => {}
        }
    }
    assert_eq!(trade_frames, facts.trade_like);
    assert_eq!(ticker_frames, facts.book_tickers);
}

#[test]
fn replay_rejects_missing_fixture_files() {
    let (publisher, _subscriber) = bounded_event_queue(8).expect("queue");
    let missing = std::env::temp_dir().join("quant-binance-does-not-exist-fixture-dir");
    let error = BinanceMarketData::replay_fixture_dir(&missing, &publisher)
        .expect_err("missing fixture directory must fail");
    assert!(matches!(error, quant_gateway::GatewayError::Transport(_)));
}

#[test]
fn depth_and_trade_timestamps_keep_four_bases_separate() {
    let records = load_ws_records();
    let exchange_info = load_json(&fixture_dir().join("rest_exchange_info.json"));
    let index = SymbolIndex::from_exchange_info(&exchange_info).expect("exchangeInfo");
    let instrument = index.instrument("BTCUSDT").expect("BTCUSDT").clone();

    let depth_record = records
        .iter()
        .find(|record| event_type(data_of(record)) == "depthUpdate")
        .expect("fixture has a depthUpdate frame");
    let data = data_of(depth_record);
    let frame = depth_record.get("msg").unwrap_or(depth_record);
    let BinanceWsMessage::Depth(event) =
        parse_ws_message(&frame.to_string()).expect("depth parses")
    else {
        panic!("expected depth message");
    };
    assert_eq!(event.event_time_ms, i64_field(data, "E"));
    assert_eq!(event.first_update_id, u64_field(data, "U"));
    assert_eq!(event.final_update_id, u64_field(data, "u"));
    assert_eq!(event.prev_final_update_id, u64_field(data, "pu"));
    assert_eq!(event.symbol, data["s"].as_str().expect("s"));
    let ctx = context_for(depth_record);
    let delta = depth_to_delta(&event, &instrument, &ctx).expect("delta");
    let stamps = delta.timestamp;
    stamps.validate().expect("valid four-basis timestamps");
    assert_eq!(
        stamps
            .exchange_ts_ns
            .expect("exchange base")
            .epoch_ms()
            .expect("ms"),
        event.event_time_ms
    );
    assert_eq!(stamps.receive_ts_ns, ctx.receive_ts_ns);
    assert_eq!(stamps.processing_ts_ns, ctx.processing_ts_ns);
    assert_eq!(stamps.monotonic_ns, ctx.monotonic_ns);
    assert_eq!(
        stamps.receive_ts_ns.epoch_ns(),
        i128::from(recv_ts_ns(depth_record))
    );

    // MessageContext::timestamps performs the lossless ms -> ns widening.
    let built = ctx.timestamps(1_700_000_000_123).expect("timestamps");
    assert_eq!(
        built.exchange_ts_ns.expect("exchange").epoch_ns(),
        1_700_000_000_123_000_000
    );
    assert!(
        ctx.timestamps(-1).is_err(),
        "negative exchange time must be rejected"
    );

    // Generic EventPublisher handle can be passed by reference as required by the API.
    fn assert_publisher_api(publisher: &EventPublisher) -> usize {
        publisher.metrics().capacity()
    }
    let (publisher, _subscriber) = bounded_event_queue(16).expect("queue");
    assert_eq!(assert_publisher_api(&publisher), 16);
}

#[test]
fn replay_aborts_instead_of_silently_dropping_events_on_a_full_queue() {
    let (publisher, _subscriber) = bounded_event_queue(1).expect("capacity-1 queue");
    let error = BinanceMarketData::replay_fixture_dir(&fixture_dir(), &publisher)
        .expect_err("bounded queue overflow must abort replay instead of returning partial data");
    let message = error.to_string();
    assert!(
        message.contains("overflow") || message.contains("dropped"),
        "unexpected replay error: {message}"
    );
}
