//! Public `/info` REST client for Hyperliquid.
//!
//! Only the unauthenticated public `/info` POST endpoint is used: no
//! credentials are read, stored, or attached to requests. Requests are paced
//! by a [`TokenBucket`] and HTTP 429/418 responses penalise that bucket.

use std::time::Duration;

use quant_gateway::{parse_retry_after_ms, GatewayConfig, GatewayError, Result, TokenBucket};
use serde_json::{json, Value};

/// Official public `/info` endpoint.
pub const DEFAULT_REST_URL: &str = "https://api.hyperliquid.xyz/info";
/// Weight charged for `POST /info {"type":"l2Book",...}` (official docs: 2).
pub const INFO_WEIGHT_L2_BOOK: u32 = 2;
/// Weight charged for `meta`, `metaAndAssetCtxs`, and `perpDexs`
/// (official docs: every documented info request other than the weight-2
/// family — `l2Book`, `allMids`, `clearinghouseState`, `orderStatus`, ... —
/// has weight 20). Budget: 1200 weight/min per IP, so metadata should be
/// cached by callers instead of fetched on every tick.
pub const INFO_WEIGHT_META: u32 = 20;

/// Penalty applied when a rate-limit response omits `Retry-After`.
const DEFAULT_RETRY_AFTER_MS: u64 = 1_000;

/// Rate-limited client for the public Hyperliquid `/info` endpoint.
#[derive(Debug)]
pub struct HyperliquidRestClient {
    client: reqwest::Client,
    url: String,
    bucket: TokenBucket,
}

impl HyperliquidRestClient {
    /// Build a client for `base_url` (an empty string selects [`DEFAULT_REST_URL`]).
    ///
    /// The client inherits the gateway read timeout and REST rate-limit budget.
    pub fn new(base_url: impl Into<String>, gateway: &GatewayConfig) -> Result<Self> {
        gateway.validate()?;
        let raw = base_url.into();
        let url = if raw.trim().is_empty() {
            DEFAULT_REST_URL.to_owned()
        } else {
            raw.trim().to_owned()
        };
        validate_endpoint(&url, &["http", "https"])?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(gateway.read_timeout_ms))
            .build()
            .map_err(GatewayError::transport)?;
        Ok(Self {
            client,
            url,
            bucket: TokenBucket::new(&gateway.rest_rate_limit),
        })
    }

    /// Endpoint URL this client posts to.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Access the shared weight bucket (inspect penalties or spend weight).
    pub fn bucket(&mut self) -> &mut TokenBucket {
        &mut self.bucket
    }

    /// `POST /info {"type":"meta"}`: perpetual universe metadata (weight 20).
    pub async fn meta(&mut self) -> Result<Value> {
        self.post_info(&json!({ "type": "meta" }), INFO_WEIGHT_META)
            .await
    }

    /// `POST /info {"type":"metaAndAssetCtxs"}`: `[meta, asset_ctxs]` pair
    /// (weight 20). `asset_ctxs[i]` aligns with `meta.universe[i]`.
    pub async fn meta_and_asset_ctxs(&mut self) -> Result<Value> {
        self.post_info(&json!({ "type": "metaAndAssetCtxs" }), INFO_WEIGHT_META)
            .await
    }

    /// `POST /info {"type":"perpDexs"}`: perp dex list used for HIP-3
    /// discovery (weight 20). The first element is `null` for the main dex.
    pub async fn perp_dexs(&mut self) -> Result<Value> {
        self.post_info(&json!({ "type": "perpDexs" }), INFO_WEIGHT_META)
            .await
    }

    /// `POST /info {"type":"l2Book","coin":coin}`: full L2 snapshot for `coin`
    /// (weight 2). The coin is validated locally first so spot or malformed
    /// names never reach the network.
    pub async fn l2_book(&mut self, coin: &str) -> Result<Value> {
        normalize_coin(coin)?;
        self.post_info(
            &json!({ "type": "l2Book", "coin": coin }),
            INFO_WEIGHT_L2_BOOK,
        )
        .await
    }

    async fn post_info(&mut self, body: &Value, weight: u32) -> Result<Value> {
        self.bucket.acquire(weight).await?;
        let response = self
            .client
            .post(&self.url)
            .json(body)
            .send()
            .await
            .map_err(GatewayError::transport)?;
        let status = response.status();
        if status.as_u16() == 429 || status.as_u16() == 418 {
            let retry_after_ms = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_retry_after_ms)
                .unwrap_or(DEFAULT_RETRY_AFTER_MS)
                .max(1);
            self.bucket.penalize(Duration::from_millis(retry_after_ms));
            return Err(GatewayError::RateLimited { retry_after_ms });
        }
        if !status.is_success() {
            let request_type = body
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(GatewayError::Transport(format!(
                "Hyperliquid /info returned HTTP {} for request type {request_type:?}",
                status.as_u16()
            )));
        }
        response.json::<Value>().await.map_err(|error| {
            GatewayError::protocol(format!("invalid JSON in /info response: {error}"))
        })
    }
}

fn normalize_coin(coin: &str) -> Result<()> {
    crate::symbols::normalize_perp_coin(coin).map(|_| ())
}

/// Validate that `url` parses and uses one of `allowed_schemes` with a host.
pub(crate) fn validate_endpoint(url: &str, allowed_schemes: &[&str]) -> Result<()> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| GatewayError::Config(format!("invalid URL {url:?}: {error}")))?;
    if !allowed_schemes.contains(&parsed.scheme()) {
        return Err(GatewayError::Config(format!(
            "URL {url:?} must use one of {allowed_schemes:?}"
        )));
    }
    if parsed.host_str().is_none() {
        return Err(GatewayError::Config(format!(
            "URL {url:?} is missing a host"
        )));
    }
    Ok(())
}
