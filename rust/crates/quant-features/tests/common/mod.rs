#![allow(dead_code)]

use std::str::FromStr;

use rust_decimal::Decimal;

use quant_core::{
    decimal_from_str, EventTimestamps, InstrumentId, MarketType, Price, Quantity, TimestampNs,
    VenueId,
};
use quant_events::{
    FundingEvent, GapAction, GapEvent, MarketEvent, OpenInterestEvent, OrderBookDelta,
    OrderBookLevel, OrderBookSnapshot, TickSide, TradeTick,
};

pub const BASE_NS: i128 = 1_700_000_100_000_000_000;
pub const MS: i128 = 1_000_000;
pub const SEC: i128 = 1_000_000_000;

pub fn dec(value: &str) -> Decimal {
    decimal_from_str(value).expect("valid decimal")
}

pub fn price(value: &str) -> Price {
    Price::new(dec(value))
}

pub fn qty(value: &str) -> Quantity {
    Quantity::new(dec(value))
}

pub fn instrument(venue: &str, base: &str, quote: &str, native: &str) -> InstrumentId {
    InstrumentId::new(
        VenueId::new(venue).expect("venue"),
        base,
        quote,
        MarketType::LinearPerpetual,
        native,
    )
    .expect("instrument")
}

pub fn binance_btc() -> InstrumentId {
    instrument("binance", "BTC", "USDT", "BTCUSDT")
}

pub fn bybit_btc() -> InstrumentId {
    instrument("bybit", "BTC", "USDT", "BTCUSDT")
}

pub fn hyperliquid_btc() -> InstrumentId {
    instrument("hyperliquid", "BTC", "USD", "BTC")
}

pub fn stamps(ts_ns: i128) -> EventTimestamps {
    let ts = TimestampNs::from_epoch_ns(ts_ns);
    EventTimestamps::new(Some(ts), ts, ts, ts_ns as u128)
}

pub fn envelope(seq: u64, ts_ns: i128, payload: MarketEvent) -> EventEnvelope {
    EventEnvelope::new(seq, stamps(ts_ns), payload).expect("valid envelope")
}

use quant_events::EventEnvelope;

fn levels(entries: &[(&str, &str)]) -> Vec<OrderBookLevel> {
    entries
        .iter()
        .map(|(price, qty)| OrderBookLevel::new(self::price(price), self::qty(qty)))
        .collect()
}

pub fn snapshot(
    symbol: &InstrumentId,
    ts_ns: i128,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    sequence: Option<u64>,
) -> MarketEvent {
    MarketEvent::OrderBookSnapshot(
        OrderBookSnapshot::new(
            symbol.clone(),
            stamps(ts_ns),
            levels(bids),
            levels(asks),
            sequence,
        )
        .expect("valid snapshot"),
    )
}

pub fn delta(
    symbol: &InstrumentId,
    ts_ns: i128,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    first_update_id: u64,
    last_update_id: u64,
    prev_update_id: u64,
) -> MarketEvent {
    MarketEvent::OrderBookDelta(
        OrderBookDelta::new(
            symbol.clone(),
            stamps(ts_ns),
            levels(bids),
            levels(asks),
            first_update_id,
            last_update_id,
            prev_update_id,
        )
        .expect("valid delta"),
    )
}

pub fn trade(
    symbol: &InstrumentId,
    ts_ns: i128,
    price: &str,
    quantity: &str,
    side: TickSide,
    trade_id: &str,
) -> MarketEvent {
    MarketEvent::TradeTick(TradeTick {
        symbol: symbol.clone(),
        timestamp: stamps(ts_ns),
        price: self::price(price),
        quantity: self::qty(quantity),
        side,
        trade_id: trade_id.to_owned(),
    })
}

pub fn funding(symbol: &InstrumentId, ts_ns: i128, rate: &str) -> MarketEvent {
    MarketEvent::FundingEvent(FundingEvent {
        symbol: symbol.clone(),
        timestamp: stamps(ts_ns),
        funding_rate: dec(rate),
        is_settled: false,
        next_funding_time: None,
    })
}

pub fn open_interest(symbol: &InstrumentId, ts_ns: i128, value: &str) -> MarketEvent {
    MarketEvent::OpenInterest(OpenInterestEvent {
        symbol: symbol.clone(),
        timestamp: stamps(ts_ns),
        open_interest: dec(value),
        open_interest_value: None,
    })
}

pub fn gap(
    symbol: &InstrumentId,
    ts_ns: i128,
    expected_sequence: u64,
    received_sequence: u64,
    missing_count: u64,
) -> MarketEvent {
    MarketEvent::Gap(GapEvent {
        symbol: symbol.clone(),
        expected_sequence,
        received_sequence,
        missing_count,
        detected_at: TimestampNs::from_epoch_ns(ts_ns),
        action: GapAction::InvalidateBookAndSuspendSignals,
    })
}

pub fn dec_approx(actual: Decimal, expected: &str, tolerance: &str) {
    let expected = Decimal::from_str(expected).expect("expected decimal");
    let tolerance = Decimal::from_str(tolerance).expect("tolerance decimal");
    let diff = (actual - expected).abs();
    assert!(
        diff <= tolerance,
        "expected {expected} ± {tolerance}, got {actual} (diff {diff})"
    );
}

pub fn f64_approx(actual: Decimal, expected: f64, tolerance: f64) {
    let actual_f64 = f64::from_str(&actual.to_string()).expect("decimal to f64");
    assert!(
        (actual_f64 - expected).abs() <= tolerance,
        "expected {expected} ± {tolerance}, got {actual} ({actual_f64})"
    );
}
