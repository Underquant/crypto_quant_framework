//! Hyperliquid public market-data gateway.
//!
//! Scope is **public market data only**: this crate reads no credentials,
//! signs no requests, and only talks to the public `/info` REST endpoint and
//! the public WebSocket feed. Orders, private channels and builder-deployed
//! (HIP-3) dex-specific endpoints are out of scope.
//!
//! Modules:
//! - [`symbols`]: perpetual coin normalization and `/info {"type":"meta"}` parsing;
//! - [`messages`]: WebSocket frame parsing and event conversion;
//! - [`rest`]: rate-limited public `/info` REST client;
//! - [`gateway`]: reconnecting WebSocket session, heartbeats and fixture replay.

#![forbid(unsafe_code)]

pub mod gateway;
pub mod messages;
pub mod rest;
pub mod symbols;

pub use gateway::{
    GatewayStats, HyperliquidConfig, HyperliquidMarketData, ReplayStats, DEFAULT_WS_URL,
};
pub use messages::{
    active_asset_ctx_to_funding, l2book_to_snapshot, parse_ws_message, parse_ws_value,
    rest_l2book_to_snapshot, trade_to_tick, unwrap_recorded_ws_line, ActiveAssetCtxMessage,
    AssetCtx, HyperliquidWsMessage, L2BookLevel, L2BookMessage, MessageContext, TradeMessage,
};
pub use rest::{HyperliquidRestClient, DEFAULT_REST_URL, INFO_WEIGHT_L2_BOOK, INFO_WEIGHT_META};
pub use symbols::{
    is_spot_coin, normalize_perp_coin, HyperliquidMeta, PerpAssetMeta, HYPERLIQUID_QUOTE,
    HYPERLIQUID_VENUE,
};
