//! Shared helpers for unit tests.

use quant_core::{InstrumentId, MarketType, VenueId};
use quant_events::{
    ConnectionState, ConnectionStateEvent, EventEnvelope, EventTimestamps, MarketEvent, Price,
    Quantity, TickSide, TradeTick,
};

pub(crate) fn symbol() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("symbol")
}

pub(crate) fn other_symbol() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "ETH",
        "USDT",
        MarketType::LinearPerpetual,
        "ETHUSDT",
    )
    .expect("symbol")
}

pub(crate) fn connection_event(state: ConnectionState) -> ConnectionStateEvent {
    ConnectionStateEvent {
        symbol: None,
        timestamp: EventTimestamps::capture_without_exchange_ts().expect("timestamps"),
        state,
        reason: None,
    }
}

pub(crate) fn trade_event() -> MarketEvent {
    MarketEvent::TradeTick(TradeTick {
        symbol: symbol(),
        timestamp: EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("stamps"),
        price: Price::from_str_exact("42000.00").expect("price"),
        quantity: Quantity::from_str_exact("0.5").expect("qty"),
        side: TickSide::Buy,
        trade_id: "1".to_owned(),
    })
}

pub(crate) fn envelope(sequence: u64, event: MarketEvent) -> EventEnvelope {
    let timestamps = event
        .timestamps()
        .copied()
        .unwrap_or_else(|| EventTimestamps::capture_without_exchange_ts().expect("timestamps"));
    EventEnvelope::new(sequence, timestamps, event).expect("envelope")
}
