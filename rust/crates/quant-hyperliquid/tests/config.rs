use quant_gateway::{
    GatewayConfig, GatewayError, HeartbeatConfig, QueueConfig, RateLimitConfig, ReconnectConfig,
};
use quant_hyperliquid::{HyperliquidConfig, HyperliquidMarketData};

#[test]
fn default_config_targets_public_endpoints() {
    let config = HyperliquidConfig::default();
    assert_eq!(config.rest_url, "https://api.hyperliquid.xyz/info");
    assert_eq!(config.ws_url, "wss://api.hyperliquid.xyz/ws");
    assert_eq!(config.coins, vec!["BTC".to_owned()]);
    assert!(config.include_trades);
    assert!(config.include_asset_ctx);
    assert_eq!(
        config.gateway.rest_rate_limit,
        RateLimitConfig::hyperliquid_default()
    );
    config.validate().expect("default config is valid");
    let gateway = HyperliquidMarketData::new(config).expect("gateway constructs");
    assert_eq!(gateway.config().coins, vec!["BTC".to_owned()]);
}

#[test]
fn invalid_configs_are_rejected_with_config_errors() {
    let base = HyperliquidConfig::default();
    let cases: Vec<(&str, HyperliquidConfig)> = vec![
        (
            "empty coins",
            HyperliquidConfig {
                coins: Vec::new(),
                ..base.clone()
            },
        ),
        (
            "duplicate coins",
            HyperliquidConfig {
                coins: vec!["BTC".into(), "ETH".into(), "BTC".into()],
                ..base.clone()
            },
        ),
        (
            "spot coin",
            HyperliquidConfig {
                coins: vec!["@107".into()],
                ..base.clone()
            },
        ),
        (
            "slash coin",
            HyperliquidConfig {
                coins: vec!["PURR/USDC".into()],
                ..base.clone()
            },
        ),
        (
            "whitespace coin",
            HyperliquidConfig {
                coins: vec!["BT C".into()],
                ..base.clone()
            },
        ),
        (
            "empty coin string",
            HyperliquidConfig {
                coins: vec![String::new()],
                ..base.clone()
            },
        ),
        (
            "unparseable rest url",
            HyperliquidConfig {
                rest_url: "not a url".into(),
                ..base.clone()
            },
        ),
        (
            "websocket scheme on rest url",
            HyperliquidConfig {
                rest_url: "wss://api.hyperliquid.xyz/info".into(),
                ..base.clone()
            },
        ),
        (
            "rest url without host",
            HyperliquidConfig {
                rest_url: "https://".into(),
                ..base.clone()
            },
        ),
        (
            "http scheme on ws url",
            HyperliquidConfig {
                ws_url: "http://127.0.0.1:1/ws".into(),
                ..base.clone()
            },
        ),
        (
            "empty ws url",
            HyperliquidConfig {
                ws_url: String::new(),
                ..base.clone()
            },
        ),
        (
            "zero queue capacity",
            HyperliquidConfig {
                gateway: GatewayConfig {
                    queue: QueueConfig { capacity: 0 },
                    ..base.gateway.clone()
                },
                ..base.clone()
            },
        ),
        (
            "ping interval not below stale timeout",
            HyperliquidConfig {
                gateway: GatewayConfig {
                    heartbeat: HeartbeatConfig {
                        ping_interval_ms: 30_000,
                        stale_after_ms: 30_000,
                        ..base.gateway.heartbeat
                    },
                    ..base.gateway.clone()
                },
                ..base.clone()
            },
        ),
        (
            "zero reconnect attempts",
            HyperliquidConfig {
                gateway: GatewayConfig {
                    reconnect: ReconnectConfig {
                        max_attempts: Some(0),
                        ..base.gateway.reconnect
                    },
                    ..base.gateway.clone()
                },
                ..base.clone()
            },
        ),
        (
            "zero rate limit capacity",
            HyperliquidConfig {
                gateway: GatewayConfig {
                    rest_rate_limit: RateLimitConfig {
                        capacity: 0,
                        ..base.gateway.rest_rate_limit
                    },
                    ..base.gateway.clone()
                },
                ..base.clone()
            },
        ),
        (
            "zero read timeout",
            HyperliquidConfig {
                gateway: GatewayConfig {
                    read_timeout_ms: 0,
                    ..base.gateway.clone()
                },
                ..base.clone()
            },
        ),
    ];

    for (label, config) in cases {
        let error = config
            .validate()
            .expect_err(&format!("{label} must be rejected"));
        assert!(
            matches!(error, GatewayError::Config(_)),
            "{label}: expected Config error, got {error:?}"
        );
        let error = HyperliquidMarketData::new(config)
            .expect_err(&format!("{label} must also fail gateway construction"));
        assert!(
            matches!(error, GatewayError::Config(_)),
            "{label}: expected Config error from new(), got {error:?}"
        );
    }
}

#[test]
fn multi_coin_config_with_builder_and_mixed_case_coins_is_valid() {
    let config = HyperliquidConfig {
        coins: vec![
            "BTC".into(),
            "ETH".into(),
            "kPEPE".into(),
            "xyz:TSLA".into(),
        ],
        ..HyperliquidConfig::default()
    };
    config.validate().expect("distinct valid perp coins");
    HyperliquidMarketData::new(config).expect("gateway constructs");
}
