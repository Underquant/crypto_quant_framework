//! Hyperliquid WebSocket frame parsing and market-event conversion.
//!
//! Every Hyperliquid WebSocket frame is a JSON envelope
//! `{"channel": "<name>", "data": ...}`. [`parse_ws_message`] classifies the
//! envelope; the `*_to_*` converters turn venue payloads into validated
//! [`quant_events`] values using exact decimals only (no floating point).

use quant_core::{decimal_from_str, EventTimestamps, InstrumentId, Price, Quantity};
use quant_events::{FundingEvent, OrderBookLevel, OrderBookSnapshot, TickSide, TradeTick};
use quant_gateway::{GatewayError, Result};
use serde_json::Value;

/// One price level of an `l2Book` message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L2BookLevel {
    /// Price as the exact decimal string sent by the venue.
    pub px: String,
    /// Size as the exact decimal string sent by the venue.
    pub sz: String,
    /// Number of orders at this level (0 when the venue omits it).
    pub n: u32,
}

/// `l2Book` payload. Each message is a complete order book snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L2BookMessage {
    pub coin: String,
    /// Venue timestamp in epoch milliseconds.
    pub time_ms: i64,
    /// Bid levels as received (best-first ordering is enforced on conversion).
    pub bids: Vec<L2BookLevel>,
    /// Ask levels as received.
    pub asks: Vec<L2BookLevel>,
}

/// One trade inside a `trades` channel message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeMessage {
    pub coin: String,
    /// Aggressor side: `"B"` = buy, `"A"` = sell. Not guessed when unknown.
    pub side: String,
    pub px: String,
    pub sz: String,
    /// Venue timestamp in epoch milliseconds.
    pub time_ms: i64,
    pub hash: String,
    pub tid: u64,
    pub users: Vec<String>,
}

/// `activeAssetCtx` context block for a perpetual asset.
///
/// The WebSocket `activeAssetCtx` context and the REST `metaAndAssetCtxs`
/// context do not carry the same field set: `premium`, `impactPxs` and
/// `dayBaseVlm` only appear in REST, and the official docs show nullable
/// `premium`/`midPx`/`impactPxs`. Every numeric field is therefore optional at
/// parse time; converters return a protocol error only when a field they
/// actually need (currently `funding`) is missing or not a decimal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetCtx {
    /// Current (predicted) funding rate, per hour, as a decimal string.
    pub funding: Option<String>,
    pub open_interest: Option<String>,
    pub prev_day_px: Option<String>,
    pub day_ntl_vlm: Option<String>,
    pub premium: Option<String>,
    pub oracle_px: Option<String>,
    pub mark_px: Option<String>,
    pub mid_px: Option<String>,
    /// Impact bid/ask prices; empty when absent or null.
    pub impact_pxs: Vec<String>,
    pub day_base_vlm: Option<String>,
}

/// `activeAssetCtx` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveAssetCtxMessage {
    pub coin: String,
    pub ctx: AssetCtx,
}

/// Classified Hyperliquid WebSocket frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HyperliquidWsMessage {
    SubscriptionResponse {
        subscription_type: String,
        coin: Option<String>,
    },
    L2Book(L2BookMessage),
    /// `trades` channel: `data` is an array and may carry several trades.
    Trades(Vec<TradeMessage>),
    ActiveAssetCtx(ActiveAssetCtxMessage),
    Pong,
    Error(String),
    Unknown {
        channel: String,
    },
}

/// Local-clock capture helper shared by every converter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessageContext;

impl MessageContext {
    /// Capture local receive/processing/monotonic clocks, optionally widening
    /// an exchange timestamp from epoch milliseconds to nanoseconds.
    pub fn capture(exchange_ms: Option<i64>) -> Result<EventTimestamps> {
        match exchange_ms {
            Some(ms) => Ok(EventTimestamps::from_exchange_ms(ms)?),
            None => Ok(EventTimestamps::capture_without_exchange_ts()?),
        }
    }

    /// Capture local clocks for events without an exchange timestamp.
    pub fn capture_now() -> Result<EventTimestamps> {
        Ok(EventTimestamps::capture_without_exchange_ts()?)
    }
}

/// Parse one text frame: `{"channel": "...", "data": ...}`.
///
/// Invalid JSON, a non-object frame, or a missing/non-string `channel` is a
/// [`GatewayError::Protocol`] error. An unrecognized channel name is a valid
/// frame reported as [`HyperliquidWsMessage::Unknown`].
pub fn parse_ws_message(text: &str) -> Result<HyperliquidWsMessage> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| protocol(format!("invalid Hyperliquid websocket JSON: {error}")))?;
    parse_ws_value(&value)
}

/// Same as [`parse_ws_message`] for an already-decoded JSON value.
pub fn parse_ws_value(value: &Value) -> Result<HyperliquidWsMessage> {
    let obj = value
        .as_object()
        .ok_or_else(|| protocol("websocket frame must be a JSON object"))?;
    let channel = obj
        .get("channel")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol("websocket frame missing string \"channel\""))?;
    let data = obj.get("data");
    match channel {
        "pong" => Ok(HyperliquidWsMessage::Pong),
        "error" => Ok(HyperliquidWsMessage::Error(match data {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => "unspecified error frame".to_owned(),
        })),
        "subscriptionResponse" => parse_subscription_response(data),
        "l2Book" => parse_l2book_value(data).map(HyperliquidWsMessage::L2Book),
        "trades" => parse_trades_value(data).map(HyperliquidWsMessage::Trades),
        "activeAssetCtx" => {
            parse_active_asset_ctx_value(data).map(HyperliquidWsMessage::ActiveAssetCtx)
        }
        other => Ok(HyperliquidWsMessage::Unknown {
            channel: other.to_owned(),
        }),
    }
}

/// Unwrap one line of a recorded `ws_*.jsonl` fixture.
///
/// The P2 recorder stores each frame as
/// `{"recv_ts_ns": <local ns>, "msg": <raw Hyperliquid frame>}`; plain frames
/// without the `msg` wrapper are returned unchanged.
pub fn unwrap_recorded_ws_line(line: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(line)
        .map_err(|error| protocol(format!("invalid recorded websocket line: {error}")))?;
    if let Some(msg) = value.as_object().and_then(|obj| obj.get("msg")) {
        return Ok(msg.clone());
    }
    Ok(value)
}

/// Convert an `l2Book` message into a validated full [`OrderBookSnapshot`].
///
/// Bids are sorted strictly descending, asks strictly ascending; zero-size
/// levels are dropped. `sequence` is `None` because Hyperliquid book messages
/// carry no update id. Exchange time is `time_ms` widened to nanoseconds while
/// the other time bases are captured locally.
pub fn l2book_to_snapshot(
    msg: &L2BookMessage,
    symbol: &InstrumentId,
    _ctx: &MessageContext,
) -> Result<OrderBookSnapshot> {
    ensure_coin_matches(&msg.coin, symbol)?;
    let bids = convert_levels(&msg.bids, true)?;
    let asks = convert_levels(&msg.asks, false)?;
    let timestamp = MessageContext::capture(Some(msg.time_ms))?;
    Ok(OrderBookSnapshot::new(
        symbol.clone(),
        timestamp,
        bids,
        asks,
        None,
    )?)
}

/// Convert a REST `/info {"type":"l2Book","coin":...}` body into a snapshot.
pub fn rest_l2book_to_snapshot(
    json: &Value,
    symbol: &InstrumentId,
    ctx: &MessageContext,
) -> Result<OrderBookSnapshot> {
    let msg = parse_l2book_value(Some(json))?;
    l2book_to_snapshot(&msg, symbol, ctx)
}

/// Convert one trade into a [`TradeTick`].
///
/// `side` is `"B"` -> [`TickSide::Buy`] (buy aggressor) and `"A"` ->
/// [`TickSide::Sell`] (sell aggressor); any other value is a protocol error.
/// `trade_id` is the decimal string of `tid`.
pub fn trade_to_tick(
    msg: &TradeMessage,
    symbol: &InstrumentId,
    _ctx: &MessageContext,
) -> Result<TradeTick> {
    ensure_coin_matches(&msg.coin, symbol)?;
    let side = match msg.side.as_str() {
        "B" => TickSide::Buy,
        "A" => TickSide::Sell,
        other => {
            return Err(protocol(format!(
                "unsupported trade side {other:?}; expected \"A\" or \"B\""
            )));
        }
    };
    let price = decimal_from_str(&msg.px)
        .map_err(|error| protocol(format!("invalid trade price {:?}: {error}", msg.px)))?;
    if !price.is_sign_positive() || price.is_zero() {
        return Err(protocol(format!(
            "trade price must be positive, got {:?}",
            msg.px
        )));
    }
    let quantity = decimal_from_str(&msg.sz)
        .map_err(|error| protocol(format!("invalid trade size {:?}: {error}", msg.sz)))?;
    if !quantity.is_sign_positive() || quantity.is_zero() {
        return Err(protocol(format!(
            "trade size must be positive, got {:?}",
            msg.sz
        )));
    }
    let timestamp = MessageContext::capture(Some(msg.time_ms))?;
    Ok(TradeTick {
        symbol: symbol.clone(),
        timestamp,
        price: Price::new(price),
        quantity: Quantity::new(quantity),
        side,
        trade_id: msg.tid.to_string(),
    })
}

/// Convert an `activeAssetCtx` message into a [`FundingEvent`].
///
/// `ctx.funding` is the current predicted funding rate (not a settled
/// payment), so `is_settled = false` and `next_funding_time = None`. The
/// channel carries no per-message timestamp; the event uses the local capture
/// clock (`exchange_ts_ns = None`).
pub fn active_asset_ctx_to_funding(
    msg: &ActiveAssetCtxMessage,
    symbol: &InstrumentId,
    _ctx: &MessageContext,
) -> Result<FundingEvent> {
    ensure_coin_matches(&msg.coin, symbol)?;
    let funding_text = msg.ctx.funding.as_deref().ok_or_else(|| {
        protocol(format!(
            "activeAssetCtx for {:?} is missing \"ctx.funding\"",
            msg.coin
        ))
    })?;
    let funding_rate = decimal_from_str(funding_text)
        .map_err(|error| protocol(format!("invalid funding rate {funding_text:?}: {error}")))?;
    Ok(FundingEvent {
        symbol: symbol.clone(),
        timestamp: MessageContext::capture_now()?,
        funding_rate,
        is_settled: false,
        next_funding_time: None,
    })
}

fn ensure_coin_matches(coin: &str, symbol: &InstrumentId) -> Result<()> {
    symbol.validate()?;
    if coin == symbol.native_symbol || coin == symbol.base {
        Ok(())
    } else {
        Err(protocol(format!(
            "payload coin {coin:?} does not match instrument {}",
            symbol.canonical()
        )))
    }
}

fn convert_levels(levels: &[L2BookLevel], descending: bool) -> Result<Vec<OrderBookLevel>> {
    let mut converted = Vec::with_capacity(levels.len());
    for level in levels {
        let price = decimal_from_str(&level.px)
            .map_err(|error| protocol(format!("invalid level price {:?}: {error}", level.px)))?;
        if !price.is_sign_positive() || price.is_zero() {
            return Err(protocol(format!(
                "level price must be positive, got {:?}",
                level.px
            )));
        }
        let quantity = decimal_from_str(&level.sz)
            .map_err(|error| protocol(format!("invalid level size {:?}: {error}", level.sz)))?;
        if quantity.is_zero() {
            // Zero-size levels denote no liquidity; drop them before validation.
            continue;
        }
        if quantity.is_sign_negative() {
            return Err(protocol(format!(
                "level size must not be negative, got {:?}",
                level.sz
            )));
        }
        converted.push(OrderBookLevel::new(
            Price::new(price),
            Quantity::new(quantity),
        ));
    }
    if descending {
        converted.sort_by_key(|level| std::cmp::Reverse(level.price));
    } else {
        converted.sort_by_key(|level| level.price);
    }
    Ok(converted)
}

fn parse_subscription_response(data: Option<&Value>) -> Result<HyperliquidWsMessage> {
    let data = data.ok_or_else(|| protocol("subscriptionResponse missing \"data\""))?;
    let subscription = data
        .get("subscription")
        .ok_or_else(|| protocol("subscriptionResponse missing \"data.subscription\""))?;
    let subscription_type = subscription
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            protocol("subscriptionResponse missing string \"data.subscription.type\"")
        })?;
    let coin = subscription
        .get("coin")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(HyperliquidWsMessage::SubscriptionResponse {
        subscription_type: subscription_type.to_owned(),
        coin,
    })
}

fn parse_l2book_value(data: Option<&Value>) -> Result<L2BookMessage> {
    let data = data.ok_or_else(|| protocol("l2Book frame missing \"data\""))?;
    let coin = required_str(data, "coin", "l2Book")?;
    let time_ms = required_i64(data, "time", "l2Book")?;
    let levels = data
        .get("levels")
        .and_then(Value::as_array)
        .ok_or_else(|| protocol("l2Book \"data.levels\" must be an array of [bids, asks]"))?;
    if levels.len() != 2 {
        return Err(protocol(format!(
            "l2Book \"data.levels\" must contain exactly 2 sides, got {}",
            levels.len()
        )));
    }
    let bids = parse_levels(&levels[0], "bids")?;
    let asks = parse_levels(&levels[1], "asks")?;
    Ok(L2BookMessage {
        coin: coin.to_owned(),
        time_ms,
        bids,
        asks,
    })
}

fn parse_levels(value: &Value, label: &str) -> Result<Vec<L2BookLevel>> {
    let items = value
        .as_array()
        .ok_or_else(|| protocol(format!("l2Book {label} side must be an array")))?;
    let mut levels = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        levels.push(
            parse_level(item)
                .map_err(|error| protocol(format!("l2Book {label}[{index}]: {error}")))?,
        );
    }
    Ok(levels)
}

fn parse_level(value: &Value) -> std::result::Result<L2BookLevel, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "level must be a JSON object".to_owned())?;
    let px = obj
        .get("px")
        .and_then(Value::as_str)
        .ok_or_else(|| "level missing string \"px\"".to_owned())?;
    let sz = obj
        .get("sz")
        .and_then(Value::as_str)
        .ok_or_else(|| "level missing string \"sz\"".to_owned())?;
    let n = match obj.get("n") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .and_then(|count| u32::try_from(count).ok())
            .ok_or_else(|| "level \"n\" must be a non-negative integer".to_owned())?,
    };
    Ok(L2BookLevel {
        px: px.to_owned(),
        sz: sz.to_owned(),
        n,
    })
}

fn parse_trades_value(data: Option<&Value>) -> Result<Vec<TradeMessage>> {
    let items = data
        .and_then(Value::as_array)
        .ok_or_else(|| protocol("trades \"data\" must be an array"))?;
    let mut trades = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        trades.push(
            parse_trade(item).map_err(|error| protocol(format!("trades[{index}]: {error}")))?,
        );
    }
    Ok(trades)
}

fn parse_trade(value: &Value) -> std::result::Result<TradeMessage, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "trade must be a JSON object".to_owned())?;
    let coin = obj
        .get("coin")
        .and_then(Value::as_str)
        .ok_or_else(|| "trade missing string \"coin\"".to_owned())?;
    let side = obj
        .get("side")
        .and_then(Value::as_str)
        .ok_or_else(|| "trade missing string \"side\"".to_owned())?;
    let px = obj
        .get("px")
        .and_then(Value::as_str)
        .ok_or_else(|| "trade missing string \"px\"".to_owned())?;
    let sz = obj
        .get("sz")
        .and_then(Value::as_str)
        .ok_or_else(|| "trade missing string \"sz\"".to_owned())?;
    let time_ms = obj
        .get("time")
        .and_then(Value::as_i64)
        .ok_or_else(|| "trade missing integer \"time\"".to_owned())?;
    let hash = obj
        .get("hash")
        .and_then(Value::as_str)
        .ok_or_else(|| "trade missing string \"hash\"".to_owned())?;
    let tid = obj
        .get("tid")
        .and_then(Value::as_u64)
        .ok_or_else(|| "trade missing non-negative integer \"tid\"".to_owned())?;
    let users = match obj.get("users") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut users = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let user = item
                    .as_str()
                    .ok_or_else(|| format!("trade users[{index}] must be a string"))?;
                users.push(user.to_owned());
            }
            users
        }
        Some(_) => return Err("trade \"users\" must be an array".to_owned()),
    };
    Ok(TradeMessage {
        coin: coin.to_owned(),
        side: side.to_owned(),
        px: px.to_owned(),
        sz: sz.to_owned(),
        time_ms,
        hash: hash.to_owned(),
        tid,
        users,
    })
}

fn parse_active_asset_ctx_value(data: Option<&Value>) -> Result<ActiveAssetCtxMessage> {
    let data = data.ok_or_else(|| protocol("activeAssetCtx frame missing \"data\""))?;
    let coin = required_str(data, "coin", "activeAssetCtx")?;
    let ctx = data
        .get("ctx")
        .and_then(Value::as_object)
        .ok_or_else(|| protocol("activeAssetCtx \"data.ctx\" must be an object"))?;
    let optional = |key: &str| -> Result<Option<String>> {
        match ctx.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(protocol(format!(
                "activeAssetCtx ctx {key:?} must be a string or null"
            ))),
        }
    };
    let impact_pxs = match ctx.get("impactPxs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut prices = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let price = item.as_str().ok_or_else(|| {
                    protocol(format!(
                        "activeAssetCtx ctx impactPxs[{index}] must be a string"
                    ))
                })?;
                prices.push(price.to_owned());
            }
            prices
        }
        Some(_) => {
            return Err(protocol(
                "activeAssetCtx ctx \"impactPxs\" must be an array or null",
            ));
        }
    };
    Ok(ActiveAssetCtxMessage {
        coin: coin.to_owned(),
        ctx: AssetCtx {
            funding: optional("funding")?,
            open_interest: optional("openInterest")?,
            prev_day_px: optional("prevDayPx")?,
            day_ntl_vlm: optional("dayNtlVlm")?,
            premium: optional("premium")?,
            oracle_px: optional("oraclePx")?,
            mark_px: optional("markPx")?,
            mid_px: optional("midPx")?,
            impact_pxs,
            day_base_vlm: optional("dayBaseVlm")?,
        },
    })
}

fn required_str<'a>(value: &'a Value, key: &str, channel: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| protocol(format!("{channel} data missing string {key:?}")))
}

fn required_i64(value: &Value, key: &str, channel: &str) -> Result<i64> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| protocol(format!("{channel} data missing integer {key:?}")))
}

fn protocol(message: impl Into<String>) -> GatewayError {
    GatewayError::Protocol(message.into())
}
