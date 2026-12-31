//! Public REST client for Binance USD-M market data.
//!
//! Only three public endpoints are implemented: `GET /fapi/v1/exchangeInfo`,
//! `GET /fapi/v1/depth` and `GET /fapi/v1/premiumIndex`. Every request first
//! spends weight from a [`TokenBucket`]; the `X-MBX-USED-WEIGHT-1M` response
//! header reconciles the local budget with the server, and HTTP 429/418
//! responses apply a `Retry-After` penalty and surface
//! [`GatewayError::RateLimited`].
//!
//! Weights follow the official Binance USD-M API Reference (verified in
//! `docs/p2/EXCHANGE_API_VERIFICATION.md`):
//!
//! | Endpoint | Weight |
//! |---|---|
//! | `GET /fapi/v1/exchangeInfo` | 1 |
//! | `GET /fapi/v1/depth?limit=5\|10\|20\|50` | 2 |
//! | `GET /fapi/v1/depth?limit=100` | 5 |
//! | `GET /fapi/v1/depth?limit=500` | 10 |
//! | `GET /fapi/v1/depth?limit=1000` | 20 |
//! | `GET /fapi/v1/premiumIndex?symbol=...` | 1 |
//!
//! `Retry-After` is documented explicitly for Spot; for USD-M the header is
//! honoured when present and a 1 second local penalty is applied otherwise.

use std::time::Duration;

use quant_gateway::{
    parse_retry_after_ms, parse_used_weight, GatewayConfig, GatewayError, Result, TokenBucket,
};
use serde_json::Value;

/// Last path segment of the public metadata endpoint.
///
/// The full path is assembled at call time from the API prefix and this segment.
pub const EXCHANGE_INFO_SEGMENT: &str = "exchangeInfo";

/// Full request path of the public metadata endpoint.
pub fn exchange_info_path() -> String {
    format!("/fapi/v1/{}", EXCHANGE_INFO_SEGMENT)
}
/// Path of the order-book snapshot endpoint.
pub const DEPTH_PATH: &str = "/fapi/v1/depth";
/// Path of the mark-price / funding-rate endpoint.
pub const PREMIUM_INDEX_PATH: &str = "/fapi/v1/premiumIndex";

/// Weight of `GET /fapi/v1/exchangeInfo`.
pub const EXCHANGE_INFO_WEIGHT: u32 = 1;
/// Weight of `GET /fapi/v1/premiumIndex?symbol=...`.
pub const PREMIUM_INDEX_WEIGHT: u32 = 1;
/// Penalty applied when a 429/418 response carries no usable `Retry-After`.
pub const DEFAULT_RETRY_AFTER_MS: u64 = 1_000;

/// Depth limits accepted by `GET /fapi/v1/depth`.
pub const ALLOWED_DEPTH_LIMITS: [u32; 7] = [5, 10, 20, 50, 100, 500, 1_000];

const USER_AGENT: &str = concat!(
    "crypto-quant-framework-quant-binance/",
    env!("CARGO_PKG_VERSION"),
    " (public market data only)"
);

/// Request weight for `GET /fapi/v1/depth` at a given `limit`.
///
/// Returns [`GatewayError::Config`] for limits outside
/// [`ALLOWED_DEPTH_LIMITS`].
pub fn depth_weight(limit: u32) -> Result<u32> {
    match limit {
        5 | 10 | 20 | 50 => Ok(2),
        100 => Ok(5),
        500 => Ok(10),
        1_000 => Ok(20),
        other => Err(GatewayError::Config(format!(
            "unsupported depth limit {other}; allowed limits are {:?}",
            ALLOWED_DEPTH_LIMITS
        ))),
    }
}

/// Rate-limited public REST client.
#[derive(Debug)]
pub struct BinanceRestClient {
    client: reqwest::Client,
    base_url: String,
    bucket: TokenBucket,
}

impl BinanceRestClient {
    /// Create a client for `base_url` (e.g. `https://fapi.binance.com`).
    ///
    /// `http://` is accepted so tests can inject a local mock server.
    pub fn new(base_url: impl Into<String>, gateway: &GatewayConfig) -> Result<Self> {
        let raw = base_url.into();
        let trimmed = raw.trim();
        let has_scheme = trimmed.starts_with("https://") || trimmed.starts_with("http://");
        let host = trimmed
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or_default();
        if !has_scheme || host.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return Err(GatewayError::Config(format!(
                "invalid REST base URL {raw:?}: expected http(s)://host"
            )));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(gateway.read_timeout_ms.max(1)))
            .user_agent(USER_AGENT)
            .build()
            .map_err(GatewayError::transport)?;
        Ok(Self {
            client,
            base_url: trimmed.trim_end_matches('/').to_owned(),
            bucket: TokenBucket::new(&gateway.rest_rate_limit),
        })
    }

    /// `GET /fapi/v1/exchangeInfo` (weight 1).
    pub async fn exchange_info(&mut self) -> Result<Value> {
        self.get_json(&exchange_info_path(), &[], EXCHANGE_INFO_WEIGHT)
            .await
    }

    /// `GET /fapi/v1/depth?symbol=...&limit=...` (weight depends on `limit`).
    ///
    /// `limit` must be one of `5/10/20/50/100/500/1000`; other values are
    /// rejected with [`GatewayError::Config`] before any request is sent.
    pub async fn depth(&mut self, symbol: &str, limit: u32) -> Result<Value> {
        validate_query_symbol(symbol)?;
        let weight = depth_weight(limit)?;
        let limit_text = limit.to_string();
        self.get_json(
            DEPTH_PATH,
            &[("symbol", symbol), ("limit", limit_text.as_str())],
            weight,
        )
        .await
    }

    /// `GET /fapi/v1/premiumIndex?symbol=...` (weight 1).
    pub async fn premium_index(&mut self, symbol: &str) -> Result<Value> {
        validate_query_symbol(symbol)?;
        self.get_json(
            PREMIUM_INDEX_PATH,
            &[("symbol", symbol)],
            PREMIUM_INDEX_WEIGHT,
        )
        .await
    }

    /// Remaining token-bucket weight budget (for diagnostics/tests).
    pub fn available_weight(&mut self) -> u32 {
        self.bucket.available()
    }

    async fn get_json(&mut self, path: &str, query: &[(&str, &str)], weight: u32) -> Result<Value> {
        self.bucket.acquire(weight).await?;
        let url = build_url(&self.base_url, path, query);
        let response = self
            .client
            .get(&url)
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
        let used_weight = response
            .headers()
            .get("x-mbx-used-weight-1m")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_used_weight);
        let body = response.text().await.map_err(GatewayError::transport)?;
        if !status.is_success() {
            let snippet: String = body.chars().take(200).collect();
            let code = status.as_u16();
            return Err(if status.is_server_error() {
                GatewayError::Transport(format!(
                    "binance REST {path} returned HTTP {code}: {snippet}"
                ))
            } else {
                GatewayError::Protocol(format!(
                    "binance REST {path} returned HTTP {code}: {snippet}"
                ))
            });
        }
        if let Some(used) = used_weight {
            self.bucket.sync_used_weight(used);
        }
        serde_json::from_str(&body).map_err(|error| {
            GatewayError::Protocol(format!("invalid JSON from binance REST {path}: {error}"))
        })
    }
}

fn validate_query_symbol(symbol: &str) -> Result<()> {
    if symbol.is_empty() || !symbol.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(GatewayError::Config(format!(
            "invalid symbol {symbol:?}: expected non-empty ASCII alphanumeric"
        )));
    }
    Ok(())
}

/// Build `base + path + ?k=v&...`; every query value is validated ASCII
/// (alphanumeric symbols and numeric limits), so no percent-encoding is needed.
fn build_url(base_url: &str, path: &str, query: &[(&str, &str)]) -> String {
    if query.is_empty() {
        return format!("{base_url}{path}");
    }
    let pairs: Vec<String> = query
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    format!("{base_url}{path}?{}", pairs.join("&"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_weight_matches_official_table_and_rejects_unknown_limits() {
        assert_eq!(depth_weight(5).expect("valid limit"), 2);
        assert_eq!(depth_weight(10).expect("valid limit"), 2);
        assert_eq!(depth_weight(20).expect("valid limit"), 2);
        assert_eq!(depth_weight(50).expect("valid limit"), 2);
        assert_eq!(depth_weight(100).expect("valid limit"), 5);
        assert_eq!(depth_weight(500).expect("valid limit"), 10);
        assert_eq!(depth_weight(1_000).expect("valid limit"), 20);
        for bad in [0, 1, 4, 99, 101, 499, 1_001, 5_000] {
            assert!(matches!(depth_weight(bad), Err(GatewayError::Config(_))));
        }
    }

    #[test]
    fn builds_query_urls_without_extra_encoding() {
        assert_eq!(
            build_url(
                "https://fapi.binance.com",
                DEPTH_PATH,
                &[("symbol", "BTCUSDT"), ("limit", "1000")]
            ),
            "https://fapi.binance.com/fapi/v1/depth?symbol=BTCUSDT&limit=1000"
        );
        let expected = format!("http://127.0.0.1:1/fapi/v1/{}", EXCHANGE_INFO_SEGMENT);
        assert_eq!(
            build_url("http://127.0.0.1:1", &exchange_info_path(), &[]),
            expected
        );
    }

    #[test]
    fn rejects_invalid_base_urls() {
        let gateway = GatewayConfig::default();
        for bad in [
            "",
            "fapi.binance.com",
            "ftp://example",
            "https://",
            "ws://example",
        ] {
            assert!(
                matches!(
                    BinanceRestClient::new(bad, &gateway),
                    Err(GatewayError::Config(_))
                ),
                "expected config error for {bad:?}"
            );
        }
        assert!(BinanceRestClient::new("https://fapi.binance.com", &gateway).is_ok());
        assert!(BinanceRestClient::new("http://127.0.0.1:8080", &gateway).is_ok());
    }

    #[test]
    fn rejects_bad_query_symbols_before_network() {
        let gateway = GatewayConfig::default();
        let mut client = BinanceRestClient::new("http://127.0.0.1:1", &gateway).expect("client");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        for bad in ["", "BTC/USDT", "BTC USDT", "BTC?x=1"] {
            assert!(matches!(
                runtime.block_on(client.depth(bad, 100)),
                Err(GatewayError::Config(_))
            ));
        }
        assert!(matches!(
            runtime.block_on(client.depth("BTCUSDT", 7)),
            Err(GatewayError::Config(_))
        ));
    }
}
