//! Binance USD-M WebSocket payload decoding and conversion into `quant-events`.
//!
//! Supported payloads (raw or wrapped in a combined-stream
//! `{"stream": "...", "data": {...}}` envelope):
//!
//! | `e` field         | Decoded as                       | Event mapping |
//! |-------------------|----------------------------------|---------------|
//! | `depthUpdate`     | [`DepthUpdateEvent`]             | [`quant_events::OrderBookDelta`] |
//! | `trade`           | [`TradePayload`] (`t`)           | [`quant_events::TradeTick`] |
//! | `aggTrade`        | [`TradePayload`] (`a`)           | [`quant_events::TradeTick`] |
//! | `bookTicker`      | [`BookTickerEvent`]              | none (no matching event type; depth stream carries L2) |
//! | `markPriceUpdate` | [`MarkPriceEvent`]               | [`quant_events::FundingEvent`] |
//! | anything else     | `BinanceWsMessage::Other`        | ignored |
//!
//! Timestamps: exchange time is widened losslessly from milliseconds to
//! nanoseconds (`TimestampNs::from_epoch_ms`); receive/processing/monotonic
//! clocks are captured locally by [`MessageContext`]. All prices/quantities are
//! parsed with `decimal_from_str`; floating point is never used.

use quant_core::{
    decimal_from_str, monotonic_now_ns, EventTimestamps, InstrumentId, Price, Quantity, TimestampNs,
};
use quant_events::TradeTick;
use quant_events::{FundingEvent, OrderBookDelta, OrderBookLevel, OrderBookSnapshot};
use quant_gateway::{GatewayError, Result};
use rust_decimal::Decimal;
use serde_json::Value;

/// Local capture of the three non-exchange time bases for one inbound frame.
///
/// The exchange base is supplied per event (`E`/`T` in milliseconds) when the
/// four-basis [`EventTimestamps`] are assembled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageContext {
    /// Local UTC time when the frame was received from the socket.
    pub receive_ts_ns: TimestampNs,
    /// Local UTC time when decoding started.
    pub processing_ts_ns: TimestampNs,
    /// Process-relative monotonic clock at receive time.
    pub monotonic_ns: u128,
}

impl MessageContext {
    /// Capture receive, processing and monotonic clocks right now.
    pub fn capture() -> Result<Self> {
        let receive_ts_ns = TimestampNs::now_utc()?;
        let processing_ts_ns = TimestampNs::now_utc()?;
        Ok(Self {
            receive_ts_ns,
            processing_ts_ns,
            monotonic_ns: monotonic_now_ns(),
        })
    }

    /// Build timestamps for an event with an exchange time in milliseconds.
    pub fn timestamps(&self, exchange_ms: i64) -> Result<EventTimestamps> {
        let exchange_ts_ns = TimestampNs::from_epoch_ms(exchange_ms)?;
        let timestamps = EventTimestamps::new(
            Some(exchange_ts_ns),
            self.receive_ts_ns,
            self.processing_ts_ns,
            self.monotonic_ns,
        );
        timestamps.validate()?;
        Ok(timestamps)
    }

    /// Build timestamps for an event that carries no exchange timestamp.
    pub fn timestamps_without_exchange(&self) -> Result<EventTimestamps> {
        let timestamps = EventTimestamps::new(
            None,
            self.receive_ts_ns,
            self.processing_ts_ns,
            self.monotonic_ns,
        );
        timestamps.validate()?;
        Ok(timestamps)
    }
}

/// Binance USD-M `depthUpdate` event (`U`/`u`/`pu` diff-depth stream).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepthUpdateEvent {
    /// Event time `E` in milliseconds.
    pub event_time_ms: i64,
    /// Transaction time `T` in milliseconds, when present.
    pub transaction_time_ms: Option<i64>,
    /// Exchange symbol `s` (e.g. `"BTCUSDT"`).
    pub symbol: String,
    /// First update id `U` in this event.
    pub first_update_id: u64,
    /// Final update id `u` in this event.
    pub final_update_id: u64,
    /// Previous final update id `pu` (0 when the venue omits it).
    pub prev_final_update_id: u64,
    /// Bid levels `[price, quantity]` as raw decimal strings; quantity `"0"` deletes.
    pub bids: Vec<(String, String)>,
    /// Ask levels `[price, quantity]` as raw decimal strings; quantity `"0"` deletes.
    pub asks: Vec<(String, String)>,
}

/// Decoded `trade` (individual trade, id field `t`) or `aggTrade` (id field `a`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradePayload {
    /// Raw event type: `"trade"` or `"aggTrade"`.
    pub event_type: String,
    /// Event time `E` in milliseconds.
    pub event_time_ms: i64,
    /// Trade time `T` in milliseconds, when present.
    pub trade_time_ms: Option<i64>,
    /// Exchange symbol `s`.
    pub symbol: String,
    /// Trade price `p` as raw decimal string.
    pub price: String,
    /// Trade quantity `q` as raw decimal string.
    pub quantity: String,
    /// Trade id: `t` for `trade`, `a` for `aggTrade`.
    pub trade_id: String,
    /// `m`: whether the buyer was the maker. `true` means the taker sold.
    pub is_buyer_maker: bool,
    /// Whether this payload came from `aggTrade`.
    pub is_agg_trade: bool,
}

/// Binance USD-M `bookTicker` event (best bid/ask).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookTickerEvent {
    /// Event time `E` in milliseconds, when present.
    pub event_time_ms: Option<i64>,
    /// Transaction time `T` in milliseconds, when present.
    pub transaction_time_ms: Option<i64>,
    /// Exchange symbol `s`.
    pub symbol: String,
    /// Update id `u`, when present.
    pub update_id: Option<u64>,
    /// Best bid price `b`.
    pub best_bid_price: String,
    /// Best bid quantity `B`.
    pub best_bid_qty: String,
    /// Best ask price `a`.
    pub best_ask_price: String,
    /// Best ask quantity `A`.
    pub best_ask_qty: String,
}

/// Binance USD-M `markPriceUpdate` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkPriceEvent {
    /// Event time `E` in milliseconds.
    pub event_time_ms: i64,
    /// Exchange symbol `s`.
    pub symbol: String,
    /// Mark price `p`.
    pub mark_price: String,
    /// Index price `i`, when present.
    pub index_price: Option<String>,
    /// Funding rate `r`, when present.
    pub funding_rate: Option<String>,
    /// Next funding time `T` in milliseconds, when present.
    pub next_funding_time_ms: Option<i64>,
}

/// Decoded WebSocket message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinanceWsMessage {
    Depth(DepthUpdateEvent),
    Trade(TradePayload),
    BookTicker(BookTickerEvent),
    MarkPrice(MarkPriceEvent),
    Other { event_type: String },
}

/// Parse one raw text frame.
///
/// Accepts both a combined-stream envelope `{"stream": "...", "data": {...}}`
/// and a bare payload object. Unsupported event types are reported as
/// [`BinanceWsMessage::Other`]; malformed JSON or missing required fields are
/// [`GatewayError::Protocol`] errors (never panics).
pub fn parse_ws_message(text: &str) -> Result<BinanceWsMessage> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| GatewayError::protocol(format!("invalid JSON frame: {error}")))?;
    let data = match value.get("stream") {
        Some(_) => value
            .get("data")
            .ok_or_else(|| GatewayError::protocol("combined stream envelope is missing `data`"))?,
        None => &value,
    };
    if !data.is_object() {
        return Err(GatewayError::protocol(
            "websocket payload is not a JSON object",
        ));
    }
    let event_type = data
        .get("e")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::protocol("websocket payload is missing event type `e`"))?;
    match event_type {
        "depthUpdate" => Ok(BinanceWsMessage::Depth(parse_depth_update(data)?)),
        "trade" => Ok(BinanceWsMessage::Trade(parse_trade(data, false)?)),
        "aggTrade" => Ok(BinanceWsMessage::Trade(parse_trade(data, true)?)),
        "bookTicker" => Ok(BinanceWsMessage::BookTicker(parse_book_ticker(data)?)),
        "markPriceUpdate" => Ok(BinanceWsMessage::MarkPrice(parse_mark_price(data)?)),
        other => Ok(BinanceWsMessage::Other {
            event_type: other.to_owned(),
        }),
    }
}

/// Convert a `depthUpdate` into a validated [`OrderBookDelta`].
///
/// Exchange timestamps use the event time `E`. Quantities equal to zero are
/// legal (they delete a price level); negative quantities and non-positive
/// prices are rejected.
pub fn depth_to_delta(
    event: &DepthUpdateEvent,
    symbol: &InstrumentId,
    ctx: &MessageContext,
) -> Result<OrderBookDelta> {
    let timestamp = ctx.timestamps(event.event_time_ms)?;
    let bids = convert_levels(&event.bids, "bid")?;
    let asks = convert_levels(&event.asks, "ask")?;
    let delta = OrderBookDelta::new(
        symbol.clone(),
        timestamp,
        bids,
        asks,
        event.first_update_id,
        event.final_update_id,
        event.prev_final_update_id,
    )?;
    Ok(delta)
}

/// Convert a `trade`/`aggTrade` payload into a validated [`TradeTick`].
///
/// Side follows the official definition: `m` means "buyer is the market maker",
/// so `m == true` yields [`quant_events::TickSide::Sell`] (the taker sold into
/// the bid) and `m == false` yields [`quant_events::TickSide::Buy`]. The
/// exchange timestamp uses trade time `T` when present, otherwise event time `E`.
pub fn trade_to_tick(
    payload: &TradePayload,
    symbol: &InstrumentId,
    ctx: &MessageContext,
) -> Result<TradeTick> {
    let exchange_ms = payload.trade_time_ms.unwrap_or(payload.event_time_ms);
    let timestamp = ctx.timestamps(exchange_ms)?;
    let price = parse_decimal(&payload.price, "trade price")?;
    let quantity = parse_decimal(&payload.quantity, "trade quantity")?;
    if price <= Decimal::ZERO {
        return Err(GatewayError::protocol(format!(
            "trade price must be positive, got {:?}",
            payload.price
        )));
    }
    if quantity <= Decimal::ZERO {
        return Err(GatewayError::protocol(format!(
            "trade quantity must be positive, got {:?}",
            payload.quantity
        )));
    }
    let side = if payload.is_buyer_maker {
        quant_events::TickSide::Sell
    } else {
        quant_events::TickSide::Buy
    };
    Ok(TradeTick {
        symbol: symbol.clone(),
        timestamp,
        price: Price::new(price),
        quantity: Quantity::new(quantity),
        side,
        trade_id: payload.trade_id.clone(),
    })
}

/// Convert a `markPriceUpdate` into a [`FundingEvent`].
///
/// The live mark-price stream reports the *predicted* funding rate, so
/// `is_settled` is explicitly `false` (unlike the Python model default of
/// `true`, which describes an already-settled funding record). `next_funding_time`
/// is `T` widened from milliseconds to nanoseconds.
pub fn funding_event_from_mark_price(
    payload: &MarkPriceEvent,
    symbol: &InstrumentId,
    ctx: &MessageContext,
) -> Result<FundingEvent> {
    let timestamp = ctx.timestamps(payload.event_time_ms)?;
    let raw_rate = payload.funding_rate.as_deref().ok_or_else(|| {
        GatewayError::protocol(format!(
            "markPriceUpdate for {} is missing funding rate `r`",
            payload.symbol
        ))
    })?;
    let funding_rate = parse_decimal(raw_rate, "funding rate")?;
    let next_funding_time = match payload.next_funding_time_ms {
        Some(ms) => Some(TimestampNs::from_epoch_ms(ms)?),
        None => None,
    };
    Ok(FundingEvent {
        symbol: symbol.clone(),
        timestamp,
        funding_rate,
        is_settled: false,
        next_funding_time,
    })
}

/// Parse a REST `GET /fapi/v1/depth` snapshot into a validated [`OrderBookSnapshot`].
///
/// `sequence` is `lastUpdateId`. Levels are sorted best-first (bids descending,
/// asks ascending); zero-quantity levels are dropped (absent liquidity), while
/// negative quantities and non-positive prices are rejected. The exchange
/// timestamp uses `E` when the response carries it.
pub fn depth_snapshot_from_rest(
    json: &Value,
    symbol: &InstrumentId,
    ctx: &MessageContext,
) -> Result<OrderBookSnapshot> {
    let last_update_id = json
        .get("lastUpdateId")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            GatewayError::protocol("depth snapshot is missing integer `lastUpdateId`")
        })?;
    let timestamp = match json.get("E").and_then(Value::as_i64) {
        Some(ms) => ctx.timestamps(ms)?,
        None => ctx.timestamps_without_exchange()?,
    };
    let mut bids = parse_rest_levels(json.get("bids"), "bids")?;
    let mut asks = parse_rest_levels(json.get("asks"), "asks")?;
    bids.sort_by_key(|level| std::cmp::Reverse(level.price));
    asks.sort_by_key(|level| level.price);
    // Validator inside `OrderBookSnapshot::new` rejects duplicates/unsorted/zero-quantity.
    let snapshot =
        OrderBookSnapshot::new(symbol.clone(), timestamp, bids, asks, Some(last_update_id))?;
    Ok(snapshot)
}

fn parse_depth_update(data: &Value) -> Result<DepthUpdateEvent> {
    const CTX: &str = "depthUpdate";
    Ok(DepthUpdateEvent {
        event_time_ms: required_i64(data, "E", CTX)?,
        transaction_time_ms: optional_i64(data, "T", CTX)?,
        symbol: required_string(data, "s", CTX)?.to_owned(),
        first_update_id: required_u64(data, "U", CTX)?,
        final_update_id: required_u64(data, "u", CTX)?,
        prev_final_update_id: optional_u64(data, "pu", CTX)?.unwrap_or(0),
        bids: parse_raw_levels(data.get("b"), "b", CTX)?,
        asks: parse_raw_levels(data.get("a"), "a", CTX)?,
    })
}

fn parse_trade(data: &Value, is_agg_trade: bool) -> Result<TradePayload> {
    let ctx = if is_agg_trade { "aggTrade" } else { "trade" };
    let id_key = if is_agg_trade { "a" } else { "t" };
    let trade_id = required_u64(data, id_key, ctx)?.to_string();
    let symbol = required_string(data, "s", ctx)?.to_owned();
    let price = required_string(data, "p", ctx)?.to_owned();
    let quantity = required_string(data, "q", ctx)?.to_owned();
    let is_buyer_maker = data
        .get("m")
        .and_then(Value::as_bool)
        .ok_or_else(|| GatewayError::protocol(format!("{ctx}: missing boolean `m`")))?;
    Ok(TradePayload {
        event_type: if is_agg_trade { "aggTrade" } else { "trade" }.to_owned(),
        event_time_ms: required_i64(data, "E", ctx)?,
        trade_time_ms: optional_i64(data, "T", ctx)?,
        symbol,
        price,
        quantity,
        trade_id,
        is_buyer_maker,
        is_agg_trade,
    })
}

fn parse_book_ticker(data: &Value) -> Result<BookTickerEvent> {
    const CTX: &str = "bookTicker";
    Ok(BookTickerEvent {
        event_time_ms: optional_i64(data, "E", CTX)?,
        transaction_time_ms: optional_i64(data, "T", CTX)?,
        symbol: required_string(data, "s", CTX)?.to_owned(),
        update_id: optional_u64(data, "u", CTX)?,
        best_bid_price: required_string(data, "b", CTX)?.to_owned(),
        best_bid_qty: required_string(data, "B", CTX)?.to_owned(),
        best_ask_price: required_string(data, "a", CTX)?.to_owned(),
        best_ask_qty: required_string(data, "A", CTX)?.to_owned(),
    })
}

fn parse_mark_price(data: &Value) -> Result<MarkPriceEvent> {
    const CTX: &str = "markPriceUpdate";
    Ok(MarkPriceEvent {
        event_time_ms: required_i64(data, "E", CTX)?,
        symbol: required_string(data, "s", CTX)?.to_owned(),
        mark_price: required_string(data, "p", CTX)?.to_owned(),
        index_price: optional_string(data, "i")?.map(str::to_owned),
        funding_rate: optional_string(data, "r")?.map(str::to_owned),
        next_funding_time_ms: optional_i64(data, "T", CTX)?,
    })
}

fn required_string<'a>(data: &'a Value, key: &str, ctx: &str) -> Result<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| GatewayError::protocol(format!("{ctx}: missing or empty `{key}`")))
}

fn optional_string<'a>(data: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value)),
        Some(_) => Err(GatewayError::protocol(format!(
            "field `{key}` must be a non-empty string"
        ))),
    }
}

fn required_i64(data: &Value, key: &str, ctx: &str) -> Result<i64> {
    data.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| GatewayError::protocol(format!("{ctx}: missing integer `{key}`")))
}

fn optional_i64(data: &Value, key: &str, ctx: &str) -> Result<Option<i64>> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| GatewayError::protocol(format!("{ctx}: `{key}` must be an integer"))),
    }
}

fn required_u64(data: &Value, key: &str, ctx: &str) -> Result<u64> {
    data.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| GatewayError::protocol(format!("{ctx}: missing unsigned integer `{key}`")))
}

fn optional_u64(data: &Value, key: &str, ctx: &str) -> Result<Option<u64>> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            GatewayError::protocol(format!("{ctx}: `{key}` must be an unsigned integer"))
        }),
    }
}

fn parse_raw_levels(value: Option<&Value>, key: &str, ctx: &str) -> Result<Vec<(String, String)>> {
    let value =
        value.ok_or_else(|| GatewayError::protocol(format!("{ctx}: missing `{key}` levels")))?;
    let entries = value
        .as_array()
        .ok_or_else(|| GatewayError::protocol(format!("{ctx}: `{key}` must be an array")))?;
    let mut levels = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let pair = entry
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| {
                GatewayError::protocol(format!(
                    "{ctx}: `{key}`[{index}] must be a [price, quantity] pair"
                ))
            })?;
        let price = pair
            .first()
            .and_then(Value::as_str)
            .filter(|raw| !raw.is_empty())
            .ok_or_else(|| {
                GatewayError::protocol(format!("{ctx}: `{key}`[{index}] price must be a string"))
            })?;
        let quantity = pair
            .get(1)
            .and_then(Value::as_str)
            .filter(|raw| !raw.is_empty())
            .ok_or_else(|| {
                GatewayError::protocol(format!("{ctx}: `{key}`[{index}] quantity must be a string"))
            })?;
        levels.push((price.to_owned(), quantity.to_owned()));
    }
    Ok(levels)
}

fn convert_levels(raw: &[(String, String)], side: &str) -> Result<Vec<OrderBookLevel>> {
    let mut levels = Vec::with_capacity(raw.len());
    for (price_raw, quantity_raw) in raw {
        let price = parse_decimal(price_raw, side)?;
        let quantity = parse_decimal(quantity_raw, side)?;
        if price <= Decimal::ZERO {
            return Err(GatewayError::protocol(format!(
                "{side} price must be positive, got {price_raw:?}"
            )));
        }
        if quantity < Decimal::ZERO {
            return Err(GatewayError::protocol(format!(
                "{side} quantity must not be negative, got {quantity_raw:?}"
            )));
        }
        levels.push(OrderBookLevel::new(
            Price::new(price),
            Quantity::new(quantity),
        ));
    }
    Ok(levels)
}

fn parse_rest_levels(value: Option<&Value>, side: &str) -> Result<Vec<OrderBookLevel>> {
    let value = value
        .ok_or_else(|| GatewayError::protocol(format!("depth snapshot is missing `{side}`")))?;
    let entries = value.as_array().ok_or_else(|| {
        GatewayError::protocol(format!("depth snapshot `{side}` is not an array"))
    })?;
    let mut levels = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let pair = entry
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| {
                GatewayError::protocol(format!(
                    "depth snapshot {side}[{index}] must be a [price, quantity] pair"
                ))
            })?;
        let price_raw = pair.first().and_then(Value::as_str).ok_or_else(|| {
            GatewayError::protocol(format!(
                "depth snapshot {side}[{index}] price must be a string"
            ))
        })?;
        let quantity_raw = pair.get(1).and_then(Value::as_str).ok_or_else(|| {
            GatewayError::protocol(format!(
                "depth snapshot {side}[{index}] quantity must be a string"
            ))
        })?;
        let price = parse_decimal(price_raw, "snapshot price")?;
        let quantity = parse_decimal(quantity_raw, "snapshot quantity")?;
        if price <= Decimal::ZERO {
            return Err(GatewayError::protocol(format!(
                "snapshot price must be positive, got {price_raw:?}"
            )));
        }
        if quantity < Decimal::ZERO {
            return Err(GatewayError::protocol(format!(
                "snapshot quantity must not be negative, got {quantity_raw:?}"
            )));
        }
        if quantity.is_zero() {
            // A zero-quantity level represents absent liquidity.
            continue;
        }
        levels.push(OrderBookLevel::new(
            Price::new(price),
            Quantity::new(quantity),
        ));
    }
    Ok(levels)
}

fn parse_decimal(raw: &str, label: &str) -> Result<Decimal> {
    decimal_from_str(raw)
        .map_err(|error| GatewayError::protocol(format!("invalid {label} {raw:?}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::{MarketType, VenueId};
    use quant_events::TickSide;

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

    fn ctx() -> MessageContext {
        MessageContext {
            receive_ts_ns: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts"),
            processing_ts_ns: TimestampNs::from_epoch_ms(1_700_000_000_001).expect("ts"),
            monotonic_ns: 42,
        }
    }

    #[test]
    fn parses_combined_and_raw_depth_payloads_equivalently() {
        let payload = r#"{"e":"depthUpdate","E":1700000000123,"T":1700000000122,"s":"BTCUSDT","U":10,"u":20,"pu":9,"b":[["100.10","1.5"],["99.00","0"]],"a":[["100.20","0.5"]]}"#;
        let raw = parse_ws_message(payload).expect("raw payload");
        let wrapped = format!(r#"{{"stream":"btcusdt@depth@100ms","data":{payload}}}"#);
        let combined = parse_ws_message(&wrapped).expect("combined envelope");
        assert_eq!(raw, combined);
        let BinanceWsMessage::Depth(event) = raw else {
            panic!("expected depth message");
        };
        assert_eq!(event.event_time_ms, 1_700_000_000_123);
        assert_eq!(event.transaction_time_ms, Some(1_700_000_000_122));
        assert_eq!(event.first_update_id, 10);
        assert_eq!(event.final_update_id, 20);
        assert_eq!(event.prev_final_update_id, 9);
        assert_eq!(event.bids.len(), 2);

        let delta = depth_to_delta(&event, &instrument(), &ctx()).expect("delta");
        assert_eq!(delta.first_update_id, 10);
        assert_eq!(delta.last_update_id, 20);
        assert_eq!(delta.prev_update_id, 9);
        assert_eq!(delta.bids[1].quantity.value(), Decimal::ZERO);
        let exchange = delta.timestamp.exchange_ts_ns.expect("exchange ts");
        assert_eq!(exchange.epoch_ms().expect("exact ms"), 1_700_000_000_123);
        assert_eq!(delta.timestamp.receive_ts_ns, ctx().receive_ts_ns);
        assert_eq!(delta.timestamp.processing_ts_ns, ctx().processing_ts_ns);
        assert_eq!(delta.timestamp.monotonic_ns, 42);
    }

    #[test]
    fn parses_trade_and_agg_trade_with_official_fields() {
        let trade = r#"{"e":"trade","E":1700000000123,"T":1700000000120,"s":"BTCUSDT","t":8614126612,"p":"50907.50","q":"0.001","X":"MARKET","m":true,"st":1}"#;
        let BinanceWsMessage::Trade(payload) = parse_ws_message(trade).expect("trade") else {
            panic!("expected trade");
        };
        assert!(!payload.is_agg_trade);
        assert_eq!(payload.trade_id, "8614126612");
        assert!(payload.is_buyer_maker);
        let tick = trade_to_tick(&payload, &instrument(), &ctx()).expect("tick");
        assert_eq!(tick.side, TickSide::Sell);
        assert_eq!(tick.trade_id, "8614126612");
        assert_eq!(
            tick.timestamp
                .exchange_ts_ns
                .expect("exchange")
                .epoch_ms()
                .expect("ms"),
            1_700_000_000_120
        );

        let agg = r#"{"e":"aggTrade","E":1700000000123,"s":"BTCUSDT","a":261892,"p":"50907.50","q":"0.002","f":100,"l":102,"T":1700000000121,"m":false}"#;
        let BinanceWsMessage::Trade(payload) = parse_ws_message(agg).expect("aggTrade") else {
            panic!("expected aggTrade");
        };
        assert!(payload.is_agg_trade);
        assert_eq!(payload.event_type, "aggTrade");
        assert_eq!(payload.trade_id, "261892");
        let tick = trade_to_tick(&payload, &instrument(), &ctx()).expect("tick");
        assert_eq!(tick.side, TickSide::Buy);
        assert_eq!(tick.trade_id, "261892");
    }

    #[test]
    fn parses_book_ticker_mark_price_and_unknown_events() {
        let ticker = r#"{"e":"bookTicker","u":12593279661023,"s":"BTCUSDT","b":"50907.50","B":"5.424","a":"50907.60","A":"11.110","T":1700000000100,"E":1700000000110}"#;
        let BinanceWsMessage::BookTicker(event) = parse_ws_message(ticker).expect("ticker") else {
            panic!("expected bookTicker");
        };
        assert_eq!(event.update_id, Some(12_593_279_661_023));
        assert_eq!(event.best_bid_price, "50907.50");
        assert_eq!(event.best_ask_qty, "11.110");

        let mark = r#"{"e":"markPriceUpdate","E":1700000000123,"s":"BTCUSDT","p":"50917.90","i":"50932.57","P":"50991.20","r":"0.00010000","T":1700000400000}"#;
        let BinanceWsMessage::MarkPrice(event) = parse_ws_message(mark).expect("mark price") else {
            panic!("expected markPriceUpdate");
        };
        assert_eq!(event.funding_rate.as_deref(), Some("0.00010000"));
        let funding =
            funding_event_from_mark_price(&event, &instrument(), &ctx()).expect("funding");
        assert!(!funding.is_settled);
        assert_eq!(
            funding.funding_rate,
            decimal_from_str("0.0001").expect("dec")
        );
        assert_eq!(
            funding
                .next_funding_time
                .expect("next funding")
                .epoch_ms()
                .expect("ms"),
            1_700_000_400_000
        );

        let BinanceWsMessage::Other { event_type } =
            parse_ws_message(r#"{"e":"kline","E":1700000000123}"#).expect("other")
        else {
            panic!("expected Other");
        };
        assert_eq!(event_type, "kline");
    }

    #[test]
    fn rejects_malformed_payloads_as_protocol_errors() {
        assert!(matches!(
            parse_ws_message("not json"),
            Err(GatewayError::Protocol(_))
        ));
        assert!(matches!(
            parse_ws_message("[]"),
            Err(GatewayError::Protocol(_))
        ));
        assert!(matches!(
            parse_ws_message(r#"{"stream":"x","data":[]}"#),
            Err(GatewayError::Protocol(_))
        ));
        assert!(matches!(
            parse_ws_message(r#"{"x":1}"#),
            Err(GatewayError::Protocol(_))
        ));
        assert!(matches!(
            parse_ws_message(r#"{"e":"depthUpdate","E":1}"#),
            Err(GatewayError::Protocol(_))
        ));
        assert!(matches!(
            parse_ws_message(r#"{"e":"trade","E":1,"s":"BTCUSDT","p":"1","q":"1"}"#),
            Err(GatewayError::Protocol(_))
        ));
    }

    #[test]
    fn rejects_non_positive_prices_and_negative_quantities() {
        let mut event = DepthUpdateEvent {
            event_time_ms: 1_700_000_000_000,
            transaction_time_ms: None,
            symbol: "BTCUSDT".into(),
            first_update_id: 5,
            final_update_id: 5,
            prev_final_update_id: 4,
            bids: vec![("0".into(), "1".into())],
            asks: vec![],
        };
        assert!(matches!(
            depth_to_delta(&event, &instrument(), &ctx()),
            Err(GatewayError::Protocol(_))
        ));
        event.bids = vec![("100".into(), "-1".into())];
        assert!(matches!(
            depth_to_delta(&event, &instrument(), &ctx()),
            Err(GatewayError::Protocol(_))
        ));
        event.bids = vec![("-100".into(), "1".into())];
        assert!(matches!(
            depth_to_delta(&event, &instrument(), &ctx()),
            Err(GatewayError::Protocol(_))
        ));
        // Zero quantity is a legal level deletion.
        event.bids = vec![("100".into(), "0".into())];
        assert!(depth_to_delta(&event, &instrument(), &ctx()).is_ok());
    }
}
