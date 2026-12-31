use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quant_core::decimal_from_str;
use quant_gateway::testkit::{HttpRequest, HttpResponse, MockHttpServer};
use quant_gateway::{GatewayConfig, GatewayError, RateLimitConfig};
use quant_hyperliquid::{
    normalize_perp_coin, rest_l2book_to_snapshot, HyperliquidMeta, HyperliquidRestClient,
    MessageContext, DEFAULT_REST_URL, INFO_WEIGHT_L2_BOOK, INFO_WEIGHT_META,
};
use serde_json::{json, Value};

fn fixture_value(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/p2/hyperliquid")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn fast_gateway_config() -> GatewayConfig {
    GatewayConfig {
        rest_rate_limit: RateLimitConfig {
            capacity: 100,
            refill_per_minute: 6_000,
        },
        read_timeout_ms: 2_000,
        ..GatewayConfig::default()
    }
}

#[tokio::test]
async fn rest_client_posts_public_info_requests() {
    let requests: Arc<Mutex<Vec<HttpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let requests_on_server = Arc::clone(&requests);
    let server = MockHttpServer::start(move |request: HttpRequest| {
        requests_on_server
            .lock()
            .expect("mutex")
            .push(request.clone());
        if request.method != "POST" || request.path != "/info" {
            return HttpResponse::text(404, "not found");
        }
        let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
        match body.get("type").and_then(Value::as_str) {
            Some("meta") => HttpResponse::json(200, &fixture_value("rest_meta.json")),
            Some("metaAndAssetCtxs") => {
                HttpResponse::json(200, &fixture_value("rest_meta_and_asset_ctxs.json"))
            }
            Some("l2Book") => {
                if body.get("coin").and_then(Value::as_str) == Some("BTC") {
                    HttpResponse::json(200, &fixture_value("rest_l2book_BTC.json"))
                } else {
                    HttpResponse::text(400, "unsupported mock coin")
                }
            }
            _ => HttpResponse::text(400, "bad request"),
        }
    })
    .await
    .expect("mock http server starts");

    let mut client =
        HyperliquidRestClient::new(format!("{}/info", server.base_url), &fast_gateway_config())
            .expect("client builds");
    assert_eq!(client.url(), format!("{}/info", server.base_url));

    let meta_json = client.meta().await.expect("meta request succeeds");
    let meta = HyperliquidMeta::from_json(&meta_json).expect("recorded meta parses");
    assert_eq!(meta.universe.len(), 235);
    assert!(meta.asset("BTC").is_some() && meta.asset("ETH").is_some());

    let combined = client
        .meta_and_asset_ctxs()
        .await
        .expect("metaAndAssetCtxs request succeeds");
    let pair = combined.as_array().expect("[meta, ctxs]");
    assert_eq!(pair.len(), 2);
    let ctxs = pair[1].as_array().expect("ctxs array");
    assert_eq!(ctxs.len(), 235);
    let funding =
        decimal_from_str(ctxs[0]["funding"].as_str().expect("funding")).expect("funding decimal");
    assert!(funding.abs() < rust_decimal::Decimal::ONE);
    let mark =
        decimal_from_str(ctxs[0]["markPx"].as_str().expect("markPx")).expect("markPx decimal");
    assert!(mark.is_sign_positive());

    let book_json = client
        .l2_book("BTC")
        .await
        .expect("l2Book request succeeds");
    let btc = normalize_perp_coin("BTC").expect("BTC");
    let snapshot = rest_l2book_to_snapshot(&book_json, &btc, &MessageContext)
        .expect("recorded l2Book converts");
    assert_eq!(snapshot.bids.len(), 20);
    assert_eq!(snapshot.asks.len(), 20);
    assert!(snapshot.is_snapshot);
    assert_eq!(snapshot.sequence, None);

    // Invalid coins are rejected locally before any HTTP request is made.
    let calls_before = requests.lock().expect("mutex").len();
    let error = client
        .l2_book("@107")
        .await
        .expect_err("spot coin rejected");
    assert!(
        matches!(error, GatewayError::Quant(_)),
        "unexpected error: {error:?}"
    );
    assert!(client.l2_book("BT C").await.is_err());
    assert!(client.l2_book("").await.is_err());
    assert_eq!(
        requests.lock().expect("mutex").len(),
        calls_before,
        "invalid coins must not reach the network"
    );

    let seen = requests.lock().expect("mutex").clone();
    assert_eq!(seen.len(), 3);
    for request in &seen {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/info");
        let content_type = request
            .headers
            .get("content-type")
            .expect("content-type header");
        assert!(
            content_type.starts_with("application/json"),
            "unexpected content-type: {content_type}"
        );
    }
    let bodies: Vec<Value> = seen
        .iter()
        .map(|request| serde_json::from_str(&request.body).expect("JSON request body"))
        .collect();
    assert_eq!(bodies[0], json!({"type": "meta"}));
    assert_eq!(bodies[1], json!({"type": "metaAndAssetCtxs"}));
    assert_eq!(bodies[2], json!({"type": "l2Book", "coin": "BTC"}));
}

#[tokio::test]
async fn rest_client_charges_documented_weight_per_request_type() {
    let server = MockHttpServer::start(|_request: HttpRequest| {
        HttpResponse::json(200, &json!({"ok": true}))
    })
    .await
    .expect("mock http server starts");
    let mut config = fast_gateway_config();
    config.rest_rate_limit = RateLimitConfig {
        capacity: 100,
        refill_per_minute: 1,
    };
    let mut client =
        HyperliquidRestClient::new(format!("{}/info", server.base_url), &config).expect("client");
    assert_eq!(client.bucket().available(), 100);

    client.l2_book("BTC").await.expect("l2Book succeeds");
    assert_eq!(
        client.bucket().available(),
        100 - INFO_WEIGHT_L2_BOOK,
        "l2Book weight is 2"
    );

    client.meta().await.expect("meta succeeds");
    assert_eq!(
        client.bucket().available(),
        100 - INFO_WEIGHT_L2_BOOK - INFO_WEIGHT_META,
        "meta weight is 20"
    );

    client
        .meta_and_asset_ctxs()
        .await
        .expect("metaAndAssetCtxs succeeds");
    client.perp_dexs().await.expect("perpDexs succeeds");
    assert_eq!(
        client.bucket().available(),
        100 - INFO_WEIGHT_L2_BOOK - 3 * INFO_WEIGHT_META,
        "metaAndAssetCtxs and perpDexs each cost 20"
    );
    assert_eq!(INFO_WEIGHT_L2_BOOK, 2);
    assert_eq!(INFO_WEIGHT_META, 20);
}

#[tokio::test]
async fn rate_limited_response_penalises_bucket_and_caller_retry_waits() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_on_server = Arc::clone(&calls);
    let server = MockHttpServer::start(move |_request: HttpRequest| {
        if calls_on_server.fetch_add(1, Ordering::SeqCst) == 0 {
            HttpResponse::json(429, &json!({"error": "rate limited"}))
                .with_header("Retry-After", "1")
        } else {
            HttpResponse::json(200, &fixture_value("rest_l2book_BTC.json"))
        }
    })
    .await
    .expect("mock http server starts");

    let mut client =
        HyperliquidRestClient::new(format!("{}/info", server.base_url), &fast_gateway_config())
            .expect("client builds");
    let started = Instant::now();
    let error = client
        .l2_book("BTC")
        .await
        .expect_err("first call is rate limited");
    match error {
        GatewayError::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 1_000),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert!(
        client.bucket().is_penalized(),
        "429 must penalise the shared weight bucket"
    );
    assert!(
        !client.bucket().try_acquire(1),
        "penalised bucket refuses weight until Retry-After elapses"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "no automatic retry inside the client"
    );
    assert!(started.elapsed() < Duration::from_millis(500));

    // Caller-driven retry: the client itself waits out the penalty before sending.
    let payload = tokio::time::timeout(Duration::from_secs(3), client.l2_book("BTC"))
        .await
        .expect("retry completes in bounded time")
        .expect("second call succeeds");
    assert_eq!(payload.get("coin").and_then(Value::as_str), Some("BTC"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "client must respect Retry-After before the next request, elapsed {:?}",
        started.elapsed()
    );
    assert!(
        !client.bucket().is_penalized(),
        "penalty window has elapsed"
    );
}

#[tokio::test]
async fn rate_limit_without_retry_after_header_uses_default_penalty() {
    let server = MockHttpServer::start(|_request: HttpRequest| {
        HttpResponse::json(418, &json!({"error": "teapot"}))
    })
    .await
    .expect("mock http server starts");
    let mut client =
        HyperliquidRestClient::new(format!("{}/info", server.base_url), &fast_gateway_config())
            .expect("client builds");
    let error = client.meta().await.expect_err("418 is rate limited");
    match error {
        GatewayError::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 1_000),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert!(client.bucket().is_penalized());
}

#[tokio::test]
async fn server_error_is_transport_error_and_does_not_penalise() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_on_server = Arc::clone(&calls);
    let server = MockHttpServer::start(move |_request: HttpRequest| {
        calls_on_server.fetch_add(1, Ordering::SeqCst);
        HttpResponse::text(503, "upstream unavailable")
    })
    .await
    .expect("mock http server starts");
    let mut client =
        HyperliquidRestClient::new(format!("{}/info", server.base_url), &fast_gateway_config())
            .expect("client builds");
    let error = client.meta().await.expect_err("503 surfaces as an error");
    assert!(
        matches!(error, GatewayError::Transport(_)),
        "expected Transport error, got {error:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "single attempt, no hidden retries"
    );
    assert!(
        !client.bucket().is_penalized(),
        "5xx must not penalise the bucket"
    );
    assert!(client.bucket().try_acquire(1));
}

#[test]
fn rest_client_url_validation_and_default_endpoint() {
    let config = fast_gateway_config();
    let client = HyperliquidRestClient::new("", &config).expect("empty URL selects default");
    assert_eq!(client.url(), DEFAULT_REST_URL);
    assert_eq!(client.url(), "https://api.hyperliquid.xyz/info");

    assert!(matches!(
        HyperliquidRestClient::new("not a url", &config),
        Err(GatewayError::Config(_))
    ));
    assert!(matches!(
        HyperliquidRestClient::new("ws://127.0.0.1:1/info", &config),
        Err(GatewayError::Config(_))
    ));
    let mut invalid_gateway = config;
    invalid_gateway.read_timeout_ms = 0;
    assert!(HyperliquidRestClient::new(DEFAULT_REST_URL, &invalid_gateway).is_err());
}
