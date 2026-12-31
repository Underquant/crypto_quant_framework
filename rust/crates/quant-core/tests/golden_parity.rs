//! Golden fixtures generated from the Python `core/` models.
//!
//! Both this Rust test and `tests/test_rust_core_parity.py` read the exact same
//! `fixtures/p1_core_golden.json` and must agree field by field.

use std::fs;
use std::str::FromStr;

use quant_core::{
    decimal_from_str, ContractSpec, EventTimestamps, FundingSchedule, InstrumentId, MarginMode,
    MarketType, Order, OrderSide, OrderStatus, OrderType, PerpetualDetails, PrecisionRule,
    PrecisionSpec, Price, QuantError, Quantity, RiskParamSource, TimeInForce, TimestampNs, VenueId,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Number, Value};

const FIXTURE_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/p1_core_golden.json"
);

fn fixture() -> Value {
    let text = fs::read_to_string(FIXTURE_PATH).expect("read golden fixture");
    serde_json::from_str(&text).expect("parse golden fixture")
}

fn dec_str(value: &str) -> rust_decimal::Decimal {
    decimal_from_str(value).expect("valid golden decimal")
}

fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value
        .get(key)
        .unwrap_or_else(|| panic!("missing field {key} in {value}"))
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

fn i64_field(value: &Value, key: &str) -> i64 {
    field(value, key)
        .as_i64()
        .unwrap_or_else(|| panic!("{key} must be an i64"))
}

fn i128_field(value: &Value, key: &str) -> i128 {
    field(value, key)
        .as_number()
        .and_then(Number::as_i128)
        .unwrap_or_else(|| panic!("{key} must be an i128"))
}

fn value_i128(value: &Value) -> i128 {
    value
        .as_number()
        .and_then(Number::as_i128)
        .unwrap_or_else(|| panic!("expected i128 number in {value}"))
}

fn enum_from_golden<T: DeserializeOwned>(value: &str) -> T {
    serde_json::from_value(Value::String(value.to_owned())).expect("valid golden enum value")
}

fn golden_symbol(value: &Value) -> InstrumentId {
    let instrument = InstrumentId::new(
        VenueId::new(str_field(value, "venue")).expect("valid venue"),
        str_field(value, "base"),
        str_field(value, "quote"),
        MarketType::from_str(str_field(value, "market_type")).expect("market type"),
        str_field(value, "native_symbol"),
    )
    .expect("valid instrument");
    assert_eq!(instrument.canonical(), str_field(value, "canonical"));
    assert_eq!(instrument.venue.as_str(), str_field(value, "venue"));
    assert_eq!(instrument.base, str_field(value, "base"));
    assert_eq!(instrument.quote, str_field(value, "quote"));
    assert_eq!(
        instrument.market_type.as_str(),
        str_field(value, "market_type")
    );
    assert_eq!(instrument.native_symbol, str_field(value, "native_symbol"));
    instrument
}

fn golden_precision_rule(value: &Value) -> PrecisionRule {
    let rule = PrecisionRule::from_strs(
        str_field(value, "step"),
        opt_str_field(value, "min_value"),
        opt_str_field(value, "max_value"),
    )
    .expect("valid precision rule");
    assert_eq!(rule.step, dec_str(str_field(value, "step")));
    assert_eq!(
        rule.min_value,
        opt_str_field(value, "min_value").map(dec_str)
    );
    assert_eq!(
        rule.max_value,
        opt_str_field(value, "max_value").map(dec_str)
    );
    assert_eq!(serde_json::to_value(&rule).expect("serialize rule"), *value);
    rule
}

fn golden_precision_spec(value: &Value) -> PrecisionSpec {
    let spec = PrecisionSpec {
        price: golden_precision_rule(field(value, "price")),
        quantity: golden_precision_rule(field(value, "quantity")),
        min_notional: opt_str_field(value, "min_notional").map(dec_str),
    };
    assert_eq!(
        spec.price.step,
        dec_str(str_field(field(value, "price"), "step"))
    );
    assert_eq!(
        spec.quantity.step,
        dec_str(str_field(field(value, "quantity"), "step"))
    );
    let mut expected = value.clone();
    expected
        .as_object_mut()
        .expect("spec object")
        .remove("validate_notional");
    assert_eq!(
        serde_json::to_value(&spec).expect("serialize spec"),
        expected
    );
    spec
}

fn golden_event_timestamps(value: &Value) -> EventTimestamps {
    let exchange = field(value, "exchange_ts_ns")
        .as_number()
        .and_then(Number::as_i128)
        .map(TimestampNs::from_epoch_ns);
    let receive = TimestampNs::from_epoch_ns(i128_field(value, "receive_ts_ns"));
    let processing = TimestampNs::from_epoch_ns(i128_field(value, "processing_ts_ns"));
    let monotonic = u64_field(value, "monotonic_ns") as u128;
    let stamps = EventTimestamps::new(exchange, receive, processing, monotonic);
    stamps
        .validate()
        .expect("golden event timestamps must be valid");
    assert_eq!(
        serde_json::to_value(stamps).expect("serialize timestamps"),
        *value
    );
    stamps
}

#[test]
fn symbols_match_python_canonical_form() {
    let root = fixture();
    for entry in root["symbols"].as_array().expect("symbols array") {
        let instrument = InstrumentId::new(
            VenueId::new(entry["venue"].as_str().expect("venue")).expect("valid venue"),
            entry["base"].as_str().expect("base"),
            entry["quote"].as_str().expect("quote"),
            MarketType::from_str(entry["market_type"].as_str().expect("market_type"))
                .expect("type"),
            entry["native_symbol"].as_str().expect("native"),
        )
        .expect("valid instrument");
        assert_eq!(
            instrument.canonical(),
            entry["canonical"].as_str().expect("canonical")
        );
        assert_eq!(
            InstrumentId::from_str(&instrument.canonical()).expect("canonical roundtrip"),
            instrument
        );
    }
}

#[test]
fn precision_rules_match_python_golden_values() {
    let root = fixture();
    let cases = root["precision"].as_array().expect("precision array");
    assert_eq!(cases.len(), 43);
    for case in cases {
        let rule = PrecisionRule::from_strs(
            case["step"].as_str().expect("step"),
            case.get("min_value").and_then(Value::as_str),
            case.get("max_value").and_then(Value::as_str),
        )
        .expect("valid rule");
        let value = dec_str(case["value"].as_str().expect("value"));
        assert_eq!(
            rule.round_down(value).expect("round_down"),
            dec_str(case["round_down"].as_str().expect("round_down")),
            "round_down mismatch for {case}"
        );
        assert_eq!(
            rule.round_up(value).expect("round_up"),
            dec_str(case["round_up"].as_str().expect("round_up")),
            "round_up mismatch for {case}"
        );
        assert_eq!(
            rule.round_half_up(value).expect("round_half_up"),
            dec_str(case["round_half_up"].as_str().expect("round_half_up")),
            "round_half_up mismatch for {case}"
        );
        assert_eq!(
            rule.is_valid(value).expect("is_valid"),
            case["is_valid"].as_bool().expect("is_valid"),
            "is_valid mismatch for {case}"
        );
    }
}

#[test]
fn precision_specs_match_python_golden_fields() {
    let cases = fixture()["precision_specs"]
        .as_array()
        .expect("precision_specs array")
        .clone();
    assert_eq!(cases.len(), 2);
    for case in cases {
        let spec = golden_precision_spec(&case);
        for check in case["validate_notional"]
            .as_array()
            .expect("notional checks")
        {
            assert_eq!(
                spec.validate_notional(
                    Price::new(dec_str(str_field(check, "price"))),
                    Quantity::new(dec_str(str_field(check, "quantity"))),
                )
                .expect("validate notional"),
                bool_field(check, "expected"),
                "notional mismatch for {check}"
            );
        }
    }
}

#[test]
fn timestamps_match_python_ms_and_rfc3339() {
    let root = fixture();
    for case in root["timestamps"].as_array().expect("timestamps array") {
        let epoch_ms = case["epoch_ms"].as_i64().expect("epoch_ms");
        let ts = TimestampNs::from_epoch_ms(epoch_ms).expect("from ms");
        assert_eq!(
            ts.epoch_ns(),
            case["epoch_ns"]
                .as_number()
                .and_then(Number::as_i128)
                .expect("epoch_ns")
        );
        assert_eq!(ts.epoch_ms().expect("exact ms"), epoch_ms);
        let golden_ns = TimestampNs::from_rfc3339(case["rfc3339"].as_str().expect("rfc3339"))
            .expect("parse golden rfc3339");
        assert_eq!(ts, golden_ns);
    }

    let sub_ms = TimestampNs::from_epoch_ns(1_700_000_000_000_123_456);
    assert_eq!(
        sub_ms.epoch_ms(),
        Err(QuantError::SubMillisecondPrecision(
            1_700_000_000_000_123_456
        ))
    );
}

#[test]
fn event_timestamps_match_four_bases() {
    let cases = fixture()["event_timestamps"]
        .as_array()
        .expect("event_timestamps array")
        .clone();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let expected_valid = bool_field(&case, "is_valid");
        let exchange = field(&case, "exchange_ts_ns")
            .as_number()
            .and_then(Number::as_i128);
        let receive = i128_field(&case, "receive_ts_ns");
        let processing = i128_field(&case, "processing_ts_ns");
        let monotonic = u64_field(&case, "monotonic_ns") as u128;
        let stamps = EventTimestamps::new(
            exchange.map(TimestampNs::from_epoch_ns),
            TimestampNs::from_epoch_ns(receive),
            TimestampNs::from_epoch_ns(processing),
            monotonic,
        );
        assert_eq!(
            stamps.validate().is_ok(),
            expected_valid,
            "{}",
            str_field(&case, "name")
        );
        assert_eq!(stamps.exchange_ts_ns.map(TimestampNs::epoch_ns), exchange);
        assert_eq!(stamps.receive_ts_ns.epoch_ns(), receive);
        assert_eq!(stamps.processing_ts_ns.epoch_ns(), processing);
        assert_eq!(stamps.monotonic_ns, monotonic);
        let encoded = serde_json::to_value(stamps).expect("serialize EventTimestamps");
        assert_eq!(encoded["exchange_ts_ns"].is_null(), exchange.is_none());
        if let Some(exchange_ns) = exchange {
            assert_eq!(value_i128(&encoded["exchange_ts_ns"]), exchange_ns);
        }
        assert_eq!(value_i128(&encoded["receive_ts_ns"]), receive);
        assert_eq!(value_i128(&encoded["processing_ts_ns"]), processing);
        assert_eq!(encoded["monotonic_ns"], u64_field(&case, "monotonic_ns"));
    }
}

#[test]
fn contract_spec_enforces_spot_perpetual_invariant() {
    let root = fixture();
    let spot = InstrumentId::new(
        VenueId::new("mock").expect("venue"),
        "ETH",
        "USDT",
        MarketType::Spot,
        "ETHUSDT",
    )
    .expect("instrument");
    let perp = InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("instrument");
    let precision = PrecisionSpec {
        price: PrecisionRule::from_strs("0.01", None, None).expect("rule"),
        quantity: PrecisionRule::from_strs("0.001", None, None).expect("rule"),
        min_notional: None,
    };
    let details = PerpetualDetails::new(
        dec_str("1"),
        MarginMode::Cross,
        dec_str("10"),
        FundingSchedule::new(8, None).expect("funding"),
        dec_str("0.01"),
        dec_str("0.001"),
        RiskParamSource::Placeholder,
    )
    .expect("details");

    assert!(root["contracts"]["spot_with_perpetual_raises"]
        .as_bool()
        .unwrap());
    assert!(
        ContractSpec::new(spot.clone(), precision.clone(), true, Some(details.clone())).is_err()
    );
    assert!(root["contracts"]["perp_without_perpetual_raises"]
        .as_bool()
        .unwrap());
    assert!(ContractSpec::new(perp.clone(), precision.clone(), true, None).is_err());
    assert!(ContractSpec::new(spot, precision.clone(), true, None).is_ok());
    assert!(ContractSpec::new(perp, precision, true, Some(details)).is_ok());
}

fn golden_perpetual_details(value: &Value) -> PerpetualDetails {
    let funding_json = field(value, "funding");
    let funding = FundingSchedule::new(
        u32::try_from(u64_field(funding_json, "interval_hours")).expect("interval hours fits u32"),
        opt_str_field(funding_json, "funding_rate_cap").map(dec_str),
    )
    .expect("valid funding schedule");
    let details = PerpetualDetails::new(
        dec_str(str_field(value, "contract_multiplier")),
        enum_from_golden(str_field(value, "default_margin_mode")),
        dec_str(str_field(value, "max_leverage")),
        funding,
        dec_str(str_field(value, "maintenance_margin_rate")),
        dec_str(str_field(value, "liquidation_fee_rate")),
        RiskParamSource::Placeholder,
    )
    .expect("valid perpetual details");
    assert_eq!(
        serde_json::to_value(&details).expect("serialize details"),
        *value
    );
    details
}

#[test]
fn contract_specs_match_python_golden_field_by_field() {
    let cases = fixture()["contract_specs"]
        .as_array()
        .expect("contract_specs array")
        .clone();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let symbol = golden_symbol(field(&case, "symbol"));
        let precision = golden_precision_spec(field(&case, "precision"));
        let is_active = bool_field(&case, "is_active");
        let perpetual = field(&case, "perpetual")
            .as_object()
            .map(|_| golden_perpetual_details(field(&case, "perpetual")));
        let contract =
            ContractSpec::new(symbol, precision, is_active, perpetual).expect("valid contract");
        assert_eq!(contract.is_active, is_active);
        assert_eq!(contract.is_perpetual(), bool_field(&case, "is_perpetual"));
        assert_eq!(
            contract.symbol.canonical(),
            str_field(field(&case, "symbol"), "canonical")
        );
        assert_eq!(
            serde_json::to_value(&contract.precision).expect("serialize precision"),
            field(&case, "precision").to_owned()
        );
        match (&contract.perpetual, field(&case, "perpetual").as_object()) {
            (Some(actual), Some(expected)) => {
                assert_eq!(
                    serde_json::to_value(actual).expect("serialize perpetual"),
                    Value::Object(expected.clone())
                );
                assert_eq!(
                    actual.maintenance_margin_source,
                    RiskParamSource::Placeholder
                );
                assert_eq!(
                    serde_json::to_value(actual.maintenance_margin_source)
                        .expect("serialize risk source"),
                    "PLACEHOLDER"
                );
            }
            (None, None) => {}
            _ => panic!("perpetual presence mismatch for {case}"),
        }
        // ContractSpec serializes symbol without the derived `canonical` helper field.
        let mut expected_encoded = case.clone();
        let expected_map = expected_encoded.as_object_mut().expect("contract object");
        expected_map.remove("is_perpetual");
        expected_map["symbol"]
            .as_object_mut()
            .expect("symbol object")
            .remove("canonical");
        assert_eq!(
            serde_json::to_value(&contract).expect("serialize contract"),
            expected_encoded
        );
    }
}

#[test]
fn order_state_machine_matches_python_golden_transitions() {
    let root = fixture();
    let created_at = TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ms");
    for case in root["orders"].as_array().expect("orders array") {
        let symbol =
            InstrumentId::from_str(case["symbol"].as_str().expect("symbol")).expect("symbol");
        let mut order = Order::new(
            case["client_order_id"].as_str().expect("id"),
            symbol,
            if case["side"].as_str() == Some("BUY") {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            },
            if case["order_type"].as_str() == Some("LIMIT") {
                OrderType::Limit
            } else {
                OrderType::Market
            },
            dec_str(case["quantity"].as_str().expect("quantity")),
            case.get("price").and_then(Value::as_str).map(dec_str),
            TimeInForce::Gtc,
            false,
            created_at,
        )
        .expect("valid order");

        let mut error: Option<QuantError> = None;
        for status in case["transitions"].as_array().expect("transitions") {
            let parsed: OrderStatus = enum_from_golden(status.as_str().expect("status"));
            if let Err(err) = order.transition_to(parsed, Some(created_at)) {
                error = Some(err);
                break;
            }
        }
        if let Some(expected_error) = case["expected_error"].as_str() {
            assert_eq!(expected_error, "InvalidOrderTransitionError");
            assert!(matches!(
                error,
                Some(QuantError::InvalidOrderTransition { .. })
            ));
        } else {
            assert!(error.is_none(), "unexpected error: {error:?}");
        }
        assert_eq!(
            order.status.as_str(),
            case["final_status"].as_str().expect("final_status")
        );
        assert_eq!(
            order.is_terminal(),
            case["is_terminal"].as_bool().expect("is_terminal")
        );
        assert_eq!(
            order.remaining_quantity().expect("remaining"),
            dec_str(
                case["remaining_quantity"]
                    .as_str()
                    .expect("remaining_quantity")
            )
        );
    }
}

fn golden_order_fields(case: &Value) -> Order {
    let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("canonical symbol");
    let created_at = TimestampNs::from_epoch_ms(i64_field(case, "created_at_ms")).expect("created");
    let mut order = Order::new(
        str_field(case, "client_order_id"),
        symbol,
        enum_from_golden(str_field(case, "side")),
        enum_from_golden(str_field(case, "order_type")),
        dec_str(str_field(case, "quantity")),
        opt_str_field(case, "price").map(dec_str),
        TimeInForce::Gtc,
        false,
        created_at,
    )
    .expect("valid order");
    order.time_in_force = enum_from_golden(str_field(case, "time_in_force"));
    order.reduce_only = bool_field(case, "reduce_only");
    order.exchange_order_id = opt_str_field(case, "exchange_order_id").map(str::to_owned);
    order.status = enum_from_golden(str_field(case, "initial_status"));
    order.filled_quantity = dec_str(str_field(case, "filled_quantity"));
    order.average_fill_price = opt_str_field(case, "average_fill_price").map(dec_str);
    order.created_at = created_at;
    order.updated_at =
        TimestampNs::from_epoch_ms(i64_field(case, "updated_at_ms")).expect("updated");
    order.rejection_reason = opt_str_field(case, "rejection_reason").map(str::to_owned);

    let transitions = field(case, "transitions").as_array().expect("transitions");
    let at_ms = field(case, "transitions_at_ms")
        .as_array()
        .expect("transitions_at_ms");
    assert_eq!(transitions.len(), at_ms.len());
    for (status, at) in transitions.iter().zip(at_ms) {
        let parsed: OrderStatus = enum_from_golden(status.as_str().expect("status"));
        order
            .transition_to(
                parsed,
                Some(TimestampNs::from_epoch_ms(at.as_i64().expect("at ms")).expect("at")),
            )
            .expect("legal golden transition");
    }
    order
}

#[test]
fn order_fields_match_python_golden_field_by_field() {
    let cases = fixture()["order_fields"]
        .as_array()
        .expect("order_fields array")
        .clone();
    assert_eq!(cases.len(), 4);
    for case in cases {
        let order = golden_order_fields(&case);
        assert_eq!(order.client_order_id, str_field(&case, "client_order_id"));
        assert_eq!(order.symbol.canonical(), str_field(&case, "symbol"));
        assert_eq!(
            serde_json::to_value(order.side).expect("serialize side"),
            field(&case, "side").to_owned()
        );
        assert_eq!(
            serde_json::to_value(order.order_type).expect("serialize order_type"),
            field(&case, "order_type").to_owned()
        );
        assert_eq!(order.quantity, dec_str(str_field(&case, "quantity")));
        assert_eq!(order.price, opt_str_field(&case, "price").map(dec_str));
        assert_eq!(
            serde_json::to_value(order.time_in_force).expect("serialize tif"),
            field(&case, "time_in_force").to_owned()
        );
        assert_eq!(order.reduce_only, bool_field(&case, "reduce_only"));
        assert_eq!(
            order.exchange_order_id.as_deref(),
            opt_str_field(&case, "exchange_order_id")
        );
        assert_eq!(order.status.as_str(), str_field(&case, "final_status"));
        assert_eq!(
            order.filled_quantity,
            dec_str(str_field(&case, "filled_quantity"))
        );
        assert_eq!(
            order.average_fill_price,
            opt_str_field(&case, "average_fill_price").map(dec_str)
        );
        assert_eq!(
            order.created_at.epoch_ns(),
            i128_field(&case, "created_at_ns")
        );
        assert_eq!(
            order.updated_at.epoch_ns(),
            i128_field(&case, "updated_at_ns")
        );
        assert_eq!(
            order.rejection_reason.as_deref(),
            opt_str_field(&case, "rejection_reason")
        );
        assert_eq!(order.is_terminal(), bool_field(&case, "is_terminal"));
        assert_eq!(
            order.remaining_quantity().expect("remaining"),
            dec_str(str_field(&case, "remaining_quantity"))
        );

        let encoded = serde_json::to_value(&order).expect("serialize Order");
        assert_eq!(
            encoded["client_order_id"],
            field(&case, "client_order_id").to_owned()
        );
        assert_eq!(encoded["quantity"], field(&case, "quantity").to_owned());
        assert_eq!(encoded["price"], field(&case, "price").to_owned());
        assert_eq!(encoded["status"], field(&case, "final_status").to_owned());
        assert_eq!(
            encoded["filled_quantity"],
            field(&case, "filled_quantity").to_owned()
        );
        assert_eq!(
            encoded["average_fill_price"],
            field(&case, "average_fill_price").to_owned()
        );
        assert_eq!(
            value_i128(&encoded["created_at"]),
            i128_field(&case, "created_at_ns")
        );
        assert_eq!(
            value_i128(&encoded["updated_at"]),
            i128_field(&case, "updated_at_ns")
        );
        assert_eq!(
            encoded["rejection_reason"],
            field(&case, "rejection_reason").to_owned()
        );
    }
}

#[derive(Debug, Serialize)]
struct GoldenLevel {
    price: rust_decimal::Decimal,
    quantity: rust_decimal::Decimal,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum GoldenTickSide {
    Buy,
    Sell,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum GoldenGapAction {
    InvalidateBookAndSuspendSignals,
}

#[derive(Debug, Serialize)]
struct GoldenOrderBookSnapshot {
    symbol: InstrumentId,
    timestamp: EventTimestamps,
    bids: Vec<GoldenLevel>,
    asks: Vec<GoldenLevel>,
    sequence: Option<u64>,
    is_snapshot: bool,
}

#[derive(Debug, Serialize)]
struct GoldenOrderBookDelta {
    symbol: InstrumentId,
    timestamp: EventTimestamps,
    bids: Vec<GoldenLevel>,
    asks: Vec<GoldenLevel>,
    first_update_id: u64,
    last_update_id: u64,
    prev_update_id: u64,
    purge: bool,
}

#[derive(Debug, Serialize)]
struct GoldenTradeTick {
    symbol: InstrumentId,
    timestamp: EventTimestamps,
    price: Price,
    quantity: Quantity,
    side: GoldenTickSide,
    trade_id: String,
}

#[derive(Debug, Serialize)]
struct GoldenFundingEvent {
    symbol: InstrumentId,
    timestamp: EventTimestamps,
    funding_rate: rust_decimal::Decimal,
    is_settled: bool,
    next_funding_time: Option<TimestampNs>,
}

#[derive(Debug, Serialize)]
struct GoldenCandle {
    symbol: InstrumentId,
    open_time: TimestampNs,
    close_time: TimestampNs,
    interval: String,
    open: Price,
    high: Price,
    low: Price,
    close: Price,
    volume: Quantity,
    quote_volume: Option<rust_decimal::Decimal>,
    trade_count: Option<u64>,
    is_closed: bool,
}

#[derive(Debug, Serialize)]
struct GoldenGapEvent {
    symbol: InstrumentId,
    expected_sequence: u64,
    received_sequence: u64,
    missing_count: u64,
    detected_at: TimestampNs,
    action: GoldenGapAction,
}

fn golden_levels(value: &Value) -> Vec<GoldenLevel> {
    value
        .as_array()
        .expect("levels array")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("level pair");
            assert_eq!(pair.len(), 2);
            GoldenLevel {
                price: dec_str(pair[0].as_str().expect("level price")),
                quantity: dec_str(pair[1].as_str().expect("level qty")),
            }
        })
        .collect()
}

fn golden_expected_event(mut case: Value) -> Value {
    let canonical = str_field(&case, "symbol").to_owned();
    let (venue, rest) = canonical.split_once(':').expect("canonical venue");
    let (pair, market_type) = rest.rsplit_once(':').expect("canonical market type");
    let (base, quote) = pair.split_once('/').expect("canonical pair");
    case["symbol"] = serde_json::json!({
        "venue": venue,
        "base": base,
        "quote": quote,
        "market_type": market_type,
        "native_symbol": format!("{base}{quote}"),
    });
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
    let market = fixture()["market_events"].clone();

    for case in market["order_book_snapshots"]
        .as_array()
        .expect("snapshots")
    {
        let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("symbol");
        let timestamp = golden_event_timestamps(field(case, "timestamp"));
        let bids = golden_levels(field(case, "bids"));
        let asks = golden_levels(field(case, "asks"));
        let sequence = field(case, "sequence").as_u64();
        let is_snapshot = bool_field(case, "is_snapshot");
        assert!(is_snapshot);
        let best_bid = bids
            .first()
            .map(|l| vec![l.price.to_string(), l.quantity.to_string()]);
        let best_ask = asks
            .first()
            .map(|l| vec![l.price.to_string(), l.quantity.to_string()]);
        assert_eq!(
            field(case, "best_bid").as_array().map(|v| v.to_vec()),
            best_bid.map(|v| v.into_iter().map(Value::String).collect::<Vec<_>>())
        );
        assert_eq!(
            field(case, "best_ask").as_array().map(|v| v.to_vec()),
            best_ask.map(|v| v.into_iter().map(Value::String).collect::<Vec<_>>())
        );
        let event = GoldenOrderBookSnapshot {
            symbol,
            timestamp,
            bids,
            asks,
            sequence,
            is_snapshot,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize snapshot"),
            golden_expected_event(case.clone())
        );
    }

    for case in market["order_book_deltas"].as_array().expect("deltas") {
        let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("symbol");
        let timestamp = golden_event_timestamps(field(case, "timestamp"));
        let bids = golden_levels(field(case, "bids"));
        let asks = golden_levels(field(case, "asks"));
        let first_update_id = u64_field(case, "first_update_id");
        let last_update_id = u64_field(case, "last_update_id");
        let prev_update_id = u64_field(case, "prev_update_id");
        assert!(first_update_id > 0 && last_update_id >= first_update_id);
        let purge = bool_field(case, "purge");
        let event = GoldenOrderBookDelta {
            symbol,
            timestamp,
            bids,
            asks,
            first_update_id,
            last_update_id,
            prev_update_id,
            purge,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize delta"),
            golden_expected_event(case.clone())
        );
    }

    for case in market["trade_ticks"].as_array().expect("trade ticks") {
        let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("symbol");
        let timestamp = golden_event_timestamps(field(case, "timestamp"));
        let price = Price::new(dec_str(str_field(case, "price")));
        let quantity = Quantity::new(dec_str(str_field(case, "quantity")));
        let side = match str_field(case, "side") {
            "BUY" => GoldenTickSide::Buy,
            "SELL" => GoldenTickSide::Sell,
            other => panic!("unknown tick side {other}"),
        };
        let trade_id = str_field(case, "trade_id").to_owned();
        let event = GoldenTradeTick {
            symbol,
            timestamp,
            price,
            quantity,
            side,
            trade_id,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize trade tick"),
            golden_expected_event(case.clone())
        );
    }

    for case in market["funding_events"].as_array().expect("funding events") {
        let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("symbol");
        let timestamp = golden_event_timestamps(field(case, "timestamp"));
        let funding_rate = dec_str(str_field(case, "funding_rate"));
        let is_settled = bool_field(case, "is_settled");
        let next = field(case, "next_funding_time").as_object().map(|next_ms| {
            let ms = i64_field_value(next_ms, "epoch_ms");
            let ts = TimestampNs::from_epoch_ms(ms).expect("next funding ms");
            assert_eq!(ts.epoch_ns(), i128_field_value(next_ms, "epoch_ns"));
            ts
        });
        let event = GoldenFundingEvent {
            symbol,
            timestamp,
            funding_rate,
            is_settled,
            next_funding_time: next,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize funding event"),
            golden_expected_event(case.clone())
        );
    }

    for case in market["candles"].as_array().expect("candles") {
        let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("symbol");
        let open_time = golden_ts_from_ms_ns(field(case, "open_time"));
        let close_time = golden_ts_from_ms_ns(field(case, "close_time"));
        let interval = str_field(case, "interval").to_owned();
        let open = Price::new(dec_str(str_field(case, "open")));
        let high = Price::new(dec_str(str_field(case, "high")));
        let low = Price::new(dec_str(str_field(case, "low")));
        let close = Price::new(dec_str(str_field(case, "close")));
        let volume = Quantity::new(dec_str(str_field(case, "volume")));
        let quote_volume = opt_str_field(case, "quote_volume").map(dec_str);
        let trade_count = field(case, "trade_count").as_u64();
        let is_closed = bool_field(case, "is_closed");
        let event = GoldenCandle {
            symbol,
            open_time,
            close_time,
            interval,
            open,
            high,
            low,
            close,
            volume,
            quote_volume,
            trade_count,
            is_closed,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize candle"),
            golden_expected_event(case.clone())
        );
    }

    for case in market["gap_events"].as_array().expect("gap events") {
        let symbol = InstrumentId::from_str(str_field(case, "symbol")).expect("symbol");
        let expected_sequence = u64_field(case, "expected_sequence");
        let received_sequence = u64_field(case, "received_sequence");
        let missing_count = u64_field(case, "missing_count");
        assert_eq!(missing_count, received_sequence - expected_sequence);
        let detected_at = TimestampNs::from_epoch_ns(i128_field(case, "detected_at_ns"));
        let action = match str_field(case, "action") {
            "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS" => {
                GoldenGapAction::InvalidateBookAndSuspendSignals
            }
            other => panic!("unknown gap action {other}"),
        };
        let event = GoldenGapEvent {
            symbol,
            expected_sequence,
            received_sequence,
            missing_count,
            detected_at,
            action,
        };
        assert_eq!(
            serde_json::to_value(&event).expect("serialize gap event"),
            golden_expected_event(case.clone())
        );
    }
}

fn golden_ts_from_ms_ns(value: &Value) -> TimestampNs {
    let ts = TimestampNs::from_epoch_ms(i64_field(value, "epoch_ms")).expect("epoch ms");
    assert_eq!(ts.epoch_ns(), i128_field(value, "epoch_ns"));
    ts
}

fn i64_field_value(value: &serde_json::Map<String, Value>, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).expect("i64 field")
}

fn i128_field_value(value: &serde_json::Map<String, Value>, key: &str) -> i128 {
    value
        .get(key)
        .and_then(Value::as_number)
        .and_then(Number::as_i128)
        .expect("i128 field")
}
