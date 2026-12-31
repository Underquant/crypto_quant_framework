//! Binance USD-M Futures **public** market-data adapter.
//!
//! Scope is strictly public market data: this crate never reads API keys,
//! secrets or environment credentials, never signs requests, and never calls
//! trading or account endpoints. It provides:
//!
//! - [`symbols`]: `exchangeInfo` parsing into canonical [`quant_core::InstrumentId`]s
//!   plus tick/step/notional filters;
//! - [`messages`]: WebSocket frame parsing (combined-stream envelope or raw
//!   payload), depth/trade/aggTrade/bookTicker/markPrice decoding into
//!   [`quant_events`] types with four-basis timestamps;
//! - [`rest`]: rate-limited public REST client (`exchangeInfo`, `depth`,
//!   `premiumIndex`) with `X-MBX-USED-WEIGHT-1M` reconciliation and
//!   `Retry-After` penalties;
//! - [`sync`]: the official "How to manage a local order book correctly"
//!   state machine (`U`/`u`/`pu` chaining on top of [`quant_orderbook::L2OrderBook`]);
//! - [`gateway`]: the Tokio WebSocket loop with bounded-queue publishing,
//!   snapshot recovery, heartbeat supervision, exponential-backoff reconnects
//!   and deterministic fixture replay.
//!
//! The crate targets Rust 1.85+ (edition 2021) and forbids `unsafe`.

#![forbid(unsafe_code)]

pub mod gateway;
pub mod messages;
pub mod rest;
pub mod symbols;
pub mod sync;

pub use gateway::{BinanceMarketData, BinanceUsdmConfig, GatewayStats, ReplayStats};
pub use messages::{
    depth_snapshot_from_rest, depth_to_delta, funding_event_from_mark_price, parse_ws_message,
    trade_to_tick, BinanceWsMessage, BookTickerEvent, DepthUpdateEvent, MarkPriceEvent,
    MessageContext, TradePayload,
};
pub use rest::{
    depth_weight, exchange_info_path, BinanceRestClient, ALLOWED_DEPTH_LIMITS, DEPTH_PATH,
    EXCHANGE_INFO_SEGMENT, PREMIUM_INDEX_PATH,
};
pub use symbols::{SymbolFilters, SymbolIndex};
pub use sync::{DepthSynchronizer, SyncEvent, SyncState};
