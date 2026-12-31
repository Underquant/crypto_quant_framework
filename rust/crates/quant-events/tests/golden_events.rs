//! Golden parity tests against the real `quant-events` structs (not mirror DTOs).

use std::fs;

use quant_core::{
    decimal_from_str, EventTimestamps, InstrumentId, MarketType, Price, QuantError, Quantity,
    TimestampNs, VenueId,
};
use quant_events::{
    Candle, EventEnvelope, FundingEvent, GapAction, GapEvent, MarketEvent, OrderBookDelta,
    OrderBookLevel, OrderBookSnapshot, TickSide, TradeTick,
};
use serde_json::{Number, Value};

const FIXTURE_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/p1_core_golden.json"
);

fn fixture() -> Value {
    let text = fs::read_to_string(FIXTURE_PATH).expect("read golden fixture");
    serde_json::from_str(&text).expect("parse golden fixture")
}

fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value
        .get(key)
        .unwrap_or_else(|| panic!("missing field {key}"))
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    field(value, key)
        .as_str()
        .unwrap_or_else(|| panic!("{key} must be a string"))
}

fn opt_str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    field(value, key).as_str()
}

fn bool_field(value: &Value, key: &str) -> bool {
    field(value, key)
        .as_bool()
        .unwrap_or_else(|| panic!("{key} must be a bool"))
}

fn u64_field(value: &Value, key: &str) -> u64 {
    field(value, key)
        .as_u64()
        .unwrap_or_else(|| panic!("{key} must be a u64"))
}

fn i128_field(value: &Value, key: &str) -> i128 {
    field(value, key)
        .as_number()
        .and_then(Number::as_i128)
        .unwrap_or_else(|| panic!("{key} must be an i128"))
}

fn dec(value: &str) -> rust_decimal::Decimal {
    decimal_from_str(value).expect("valid decimal")
}

fn golden_instrument(root: &Value, canonical: &str) -> InstrumentId {
    let entry = root["symbols"]
        .as_array()
        .expect("symbols array")
        .iter()
        .find(|s| s["canonical"] == canonical)
        .unwrap_or_else(|| panic!("unknown canonical symbol {canonical}"));
    InstrumentId::new(
        VenueId::new(str_field(entry, "venue")).expect("venue"),
        str_field(entry, "base"),
        str_field(entry, "quote"),
        str_field(entry, "market_type")
            .parse::<MarketType>()
            .expect("market type"),
        str_field(entry, "native_symbol"),
    )
    .expect("valid instrument")
}

fn expected_symbol_json(root: &Value, canonical: &str) -> Value {
    let entry = root["symbols"]
        .as_array()
        .expect("symbols array")
        .iter()
        .find(|s| s["canonical"] == canonical)
        .expect("known symbol");
    serde_json::json!({
        "venue": entry["venue"],
        "base": entry["base"],
        "quote": entry["quote"],
        "market_type": entry["market_type"],
        "native_symbol": entry["native_symbol"],
    })
}

fn golden_event_timestamps(value: &Value) -> EventTimestamps {
    let exchange = field(value, "exchange_ts_ns")
        .as_number()
        .and_then(Number::as_i128)
        .map(TimestampNs::from_epoch_ns);
    EventTimestamps::new(
        exchange,
        TimestampNs::from_epoch_ns(i128_field(value, "receive_ts_ns")),
        TimestampNs::from_epoch_ns(i128_field(value, "processing_ts_ns")),
        u64_field(value, "monotonic_ns") as u128,
    )
}

fn golden_levels(value: &Value) -> Vec<OrderBookLevel> {
    value
        .as_array()
        .expect("levels array")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("level pair");
            assert_eq!(pair.len(), 2);
            OrderBookLevel::new(
                Price::new(dec(pair[0].as_str().expect("price"))),
                Quantity::new(dec(pair[1].as_str().expect("quantity"))),
            )
        })
        .collect()
}

fn golden_expected_event(root: &Value, mut case: Value) -> Value {
    let canonical = str_field(&case, "symbol").to_owned();
    case["symbol"] = expected_symbol_json(root, &canonical);
    for key in ["bids", "asks"] {
        if let Some(raw) = case.get(key).and_then(Value::as_array).cloned() {
            let levels: Vec<Value> = raw
                .iter()
                .map(|entry| {
                    let level = entry.as_array().expect("level pair");
                    serde_json::json!({"price": level[0], "quantity": level[1]})
                })
                .collect();
            case[key] = Value::Array(levels);
        }
    }
    for key in ["next_funding_time", "open_time", "close_time"] {
        if let Some(ts_ns) = case
            .get(key)
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("epoch_ns"))
            .cloned()
        {
            case[key] = ts_ns;
        }
    }
    let map = case.as_object_mut().expect("event object");
    map.remove("best_bid");
    map.remove("best_ask");
    if let Some(detected_at) = map.remove("detected_at_ns") {
        map.insert("detected_at".to_owned(), detected_at);
    }
    case
}

#[test]
fn market_events_match_python_golden_field_by_field() {
    let root = fixture();
    let market = &root["market_events"];

    for case in market["order_book_snapshots"]
        .as_array()
        .expect("snapshots")
    {
        let symbol = golden_instrument(&root, str_field(case, "symbol"));
        let timestamp = golden_event_timestamps(field(case, "timestamp"));
        let bids = golden_levels(field(case, "bids"));
        let asks = golden_levels(field(case, "asks"));
        let sequence = field(case, "sequence").as_u64();
        assert!(bool_field(case, "is_snapshot"));
        let event =
            OrderBookSnapshot::new(symbol, timestamp, bids, asks, sequence).expect("snapshot");
        assert_eq!(
            event.best_bid().unwrap().price.to_string(),
            case["best_bid"][0]
        );
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            golden_expected_event(&root, case.clone())
        );
        let decoded: OrderBookSnapshot =
            serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap();
        assert_eq!(decoded, event);
    }

    for case in market["order_book_deltas"].as_array().expect("deltas") {
        let event = OrderBookDelta::new(
            golden_instrument(&root, str_field(case, "symbol")),
            golden_event_timestamps(field(case, "timestamp")),
            golden_levels(field(case, "bids")),
            golden_levels(field(case, "asks")),
            u64_field(case, "first_update_id"),
            u64_field(case, "last_update_id"),
            u64_field(case, "prev_update_id"),
        )
        .expect("delta")
        .with_purge(bool_field(case, "purge"));
        assert_eq!(event.purge, bool_field(case, "purge"));
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            golden_expected_event(&root, case.clone())
        );
    }

    for case in market["trade_ticks"].as_array().expect("trade ticks") {
        let event = TradeTick {
            symbol: golden_instrument(&root, str_field(case, "symbol")),
            timestamp: golden_event_timestamps(field(case, "timestamp")),
            price: Price::new(dec(str_field(case, "price"))),
            quantity: Quantity::new(dec(str_field(case, "quantity"))),
            side: match str_field(case, "side") {
                "BUY" => TickSide::Buy,
                "SELL" => TickSide::Sell,
                other => panic!("unknown tick side {other}"),
            },
            trade_id: str_field(case, "trade_id").to_owned(),
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            golden_expected_event(&root, case.clone())
        );
    }

    for case in market["funding_events"].as_array().expect("funding events") {
        let next_funding_time = field(case, "next_funding_time")
            .as_object()
            .map(|obj| TimestampNs::from_epoch_ms(obj["epoch_ms"].as_i64().unwrap()).unwrap());
        let event = FundingEvent {
            symbol: golden_instrument(&root, str_field(case, "symbol")),
            timestamp: golden_event_timestamps(field(case, "timestamp")),
            funding_rate: dec(str_field(case, "funding_rate")),
            is_settled: bool_field(case, "is_settled"),
            next_funding_time,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            golden_expected_event(&root, case.clone())
        );
    }

    for case in market["candles"].as_array().expect("candles") {
        let open_time =
            TimestampNs::from_epoch_ms(field(case, "open_time")["epoch_ms"].as_i64().unwrap())
                .unwrap();
        let close_time =
            TimestampNs::from_epoch_ms(field(case, "close_time")["epoch_ms"].as_i64().unwrap())
                .unwrap();
        assert_eq!(
            open_time.epoch_ns(),
            i128_field(field(case, "open_time"), "epoch_ns")
        );
        assert_eq!(
            close_time.epoch_ns(),
            i128_field(field(case, "close_time"), "epoch_ns")
        );
        let event = Candle {
            symbol: golden_instrument(&root, str_field(case, "symbol")),
            open_time,
            close_time,
            interval: str_field(case, "interval").to_owned(),
            open: Price::new(dec(str_field(case, "open"))),
            high: Price::new(dec(str_field(case, "high"))),
            low: Price::new(dec(str_field(case, "low"))),
            close: Price::new(dec(str_field(case, "close"))),
            volume: Quantity::new(dec(str_field(case, "volume"))),
            quote_volume: opt_str_field(case, "quote_volume").map(dec),
            trade_count: field(case, "trade_count").as_u64(),
            is_closed: bool_field(case, "is_closed"),
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            golden_expected_event(&root, case.clone())
        );
    }

    for case in market["gap_events"].as_array().expect("gap events") {
        let event = GapEvent {
            symbol: golden_instrument(&root, str_field(case, "symbol")),
            expected_sequence: u64_field(case, "expected_sequence"),
            received_sequence: u64_field(case, "received_sequence"),
            missing_count: u64_field(case, "missing_count"),
            detected_at: TimestampNs::from_epoch_ns(i128_field(case, "detected_at_ns")),
            action: match str_field(case, "action") {
                "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS" => GapAction::InvalidateBookAndSuspendSignals,
                other => panic!("unknown gap action {other}"),
            },
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            golden_expected_event(&root, case.clone())
        );
    }
}

#[test]
fn event_envelope_roundtrip_and_schema_validation() {
    let root = fixture();
    let case = &root["market_events"]["order_book_snapshots"][0];
    let timestamp = golden_event_timestamps(&case["timestamp"]);
    let snapshot = OrderBookSnapshot::new(
        golden_instrument(&root, str_field(case, "symbol")),
        timestamp,
        golden_levels(&case["bids"]),
        golden_levels(&case["asks"]),
        Some(42),
    )
    .unwrap();

    let mut envelope = EventEnvelope::new(7, timestamp, MarketEvent::OrderBookSnapshot(snapshot))
        .expect("valid envelope");
    envelope.validate().expect("valid schema");
    let json = serde_json::to_string(&envelope).expect("serialize envelope");
    let decoded: EventEnvelope = serde_json::from_str(&json).expect("decode envelope");
    assert_eq!(decoded, envelope);
    assert!(decoded.payload.symbol().is_some());
    assert!(decoded.payload.timestamps().is_some());

    envelope.schema_version += 1;
    assert_eq!(
        envelope.validate(),
        Err(QuantError::UnsupportedSchemaVersion(
            envelope.schema_version
        ))
    );
    envelope.schema_version -= 1;
    envelope.sequence = 0;
    assert!(envelope.validate().is_err());
    envelope.sequence = 7;

    // Deserializing an envelope must still pass payload validation before use.
    let raw = serde_json::json!({
        "schema_version": envelope.schema_version,
        "sequence": 7,
        "timestamps": envelope.timestamps,
        "payload": {
            "OrderBookSnapshot": {
                "symbol": expected_symbol_json(&root, str_field(case, "symbol")),
                "timestamp": envelope.timestamps,
                "bids": [{"price": "-5", "quantity": "1"}],
                "asks": [],
                "sequence": 42,
                "is_snapshot": false,
            }
        }
    });
    let forged: EventEnvelope = serde_json::from_value(raw).expect("serde decodes raw struct");
    assert!(forged.validate().is_err());
}
