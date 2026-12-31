use quant_core::{InstrumentId, MarketType, QuantError, VenueId};
use quant_gateway::GatewayError;
use quant_hyperliquid::{is_spot_coin, normalize_perp_coin, HyperliquidMeta};
use serde_json::json;

#[test]
fn btc_normalizes_to_linear_perp() {
    let symbol = normalize_perp_coin("BTC").expect("BTC is a valid perp coin");
    assert_eq!(symbol.venue.as_str(), "hyperliquid");
    assert_eq!(symbol.base, "BTC");
    assert_eq!(symbol.quote, "USD");
    assert_eq!(symbol.market_type, MarketType::LinearPerpetual);
    assert_eq!(symbol.native_symbol, "BTC");
    assert_eq!(symbol.canonical(), "hyperliquid:BTC/USD:LINEAR_PERPETUAL");
    symbol.validate().expect("normalized instrument validates");
}

#[test]
fn mixed_case_coin_spelling_is_preserved() {
    let symbol = normalize_perp_coin("kPEPE").expect("kPEPE is a valid perp coin");
    assert_eq!(symbol.base, "kPEPE");
    assert_eq!(symbol.native_symbol, "kPEPE");
    assert_eq!(symbol.quote, "USD");
    assert_eq!(symbol.canonical(), "hyperliquid:kPEPE/USD:LINEAR_PERPETUAL");
}

#[test]
fn builder_perp_prefix_is_preserved() {
    let symbol = normalize_perp_coin("xyz:TSLA").expect("builder perp name is preserved");
    assert_eq!(symbol.base, "xyz:TSLA");
    assert_eq!(symbol.native_symbol, "xyz:TSLA");
    assert_eq!(symbol.market_type, MarketType::LinearPerpetual);
}

#[test]
fn spot_and_malformed_coins_are_rejected() {
    let rejected = [
        "@107",
        "BTC@1",
        "PURR/USDC",
        "",
        " ",
        "BTC ",
        " BTC",
        "BT C",
        "BTC\n",
        "BTC\tUSD",
        "BTC\"",
        "BTC;DROP",
        "btc$",
        ":TSLA",
        "xyz:",
        "a:b:c",
    ];
    for bad in rejected {
        let error = normalize_perp_coin(bad)
            .expect_err(&format!("{bad:?} must be rejected as a perp coin"));
        assert!(
            matches!(error, GatewayError::Quant(QuantError::InvalidSymbol(_))),
            "unexpected error for {bad:?}: {error:?}"
        );
    }
}

#[test]
fn spot_coin_helper_matches_venue_notation() {
    assert!(is_spot_coin("@107"));
    assert!(is_spot_coin(" PURR/USDC "));
    assert!(!is_spot_coin("BTC"));
    assert!(!is_spot_coin("kPEPE"));
    assert!(!is_spot_coin("xyz:TSLA"));
}

#[test]
fn meta_parses_universe_and_supports_lookup() {
    let json = json!({
        "universe": [
            {"name": "BTC", "szDecimals": 5, "maxLeverage": 40, "marginTableId": 56},
            {"name": "kPEPE", "szDecimals": 0, "maxLeverage": 10, "onlyIsolated": true},
            {"name": "ETH", "szDecimals": 4, "maxLeverage": 25, "marginMode": "noCross"},
            {"name": "xyz:TSLA", "szDecimals": 2, "maxLeverage": 5}
        ],
        "marginTables": [],
        "collateralToken": 0
    });
    let meta = HyperliquidMeta::from_json(&json).expect("valid meta payload");
    assert_eq!(meta.universe.len(), 4);

    let btc = meta.asset("BTC").expect("BTC listed");
    assert_eq!(btc.sz_decimals, 5);
    assert_eq!(btc.max_leverage, Some(40));
    assert_eq!(btc.only_isolated, None);
    assert!(!btc.is_hip3);
    assert_eq!(btc.dex_prefix, None);

    let pepe = meta.asset("kPEPE").expect("kPEPE listed");
    assert_eq!(pepe.sz_decimals, 0);
    assert_eq!(pepe.max_leverage, Some(10));
    assert_eq!(pepe.only_isolated, Some(true));

    let eth = meta.asset("ETH").expect("ETH listed");
    assert_eq!(eth.max_leverage, Some(25));
    assert_eq!(eth.only_isolated, None);

    let tsla = meta.asset("xyz:TSLA").expect("builder perp listed");
    assert!(tsla.is_hip3);
    assert_eq!(tsla.dex_prefix.as_deref(), Some("xyz"));
    assert!(meta.asset("DOGE").is_none());
}

#[test]
fn meta_reverse_lookup_returns_original_coin() {
    let meta = HyperliquidMeta::from_json(&json!({
        "universe": [
            {"name": "BTC", "szDecimals": 5, "maxLeverage": 40},
            {"name": "kPEPE", "szDecimals": 0, "maxLeverage": 10},
            {"name": "xyz:TSLA", "szDecimals": 2, "maxLeverage": 5}
        ]
    }))
    .expect("valid meta");

    for coin in ["BTC", "kPEPE", "xyz:TSLA"] {
        let symbol = normalize_perp_coin(coin).expect("valid coin");
        assert_eq!(
            meta.coin_for_instrument(&symbol),
            Some(coin),
            "reverse lookup must round-trip {coin}"
        );
    }

    let unlisted = normalize_perp_coin("SOL").expect("valid coin");
    assert_eq!(meta.coin_for_instrument(&unlisted), None);

    let other_venue = InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USD",
        MarketType::LinearPerpetual,
        "BTC",
    )
    .expect("symbol");
    assert_eq!(meta.coin_for_instrument(&other_venue), None);

    let spot = InstrumentId::new(
        VenueId::new("hyperliquid").expect("venue"),
        "BTC",
        "USD",
        MarketType::Spot,
        "BTC",
    )
    .expect("symbol");
    assert_eq!(meta.coin_for_instrument(&spot), None);
}

#[test]
fn meta_rejects_malformed_payloads() {
    let cases: Vec<(&str, serde_json::Value)> = vec![
        ("not an object", json!([1, 2, 3])),
        ("missing universe", json!({"marginTables": []})),
        ("universe not an array", json!({"universe": {}})),
        ("empty universe", json!({"universe": []})),
        ("entry not an object", json!({"universe": ["BTC"]})),
        ("missing name", json!({"universe": [{"szDecimals": 2}]})),
        (
            "spot name",
            json!({"universe": [{"name": "@107", "szDecimals": 2}]}),
        ),
        ("missing szDecimals", json!({"universe": [{"name": "BTC"}]})),
        (
            "negative szDecimals",
            json!({"universe": [{"name": "BTC", "szDecimals": -1}]}),
        ),
        (
            "string szDecimals",
            json!({"universe": [{"name": "BTC", "szDecimals": "2"}]}),
        ),
        (
            "string maxLeverage",
            json!({"universe": [{"name": "BTC", "szDecimals": 2, "maxLeverage": "40"}]}),
        ),
        (
            "non-bool onlyIsolated",
            json!({"universe": [{"name": "BTC", "szDecimals": 2, "onlyIsolated": "yes"}]}),
        ),
        (
            "duplicate asset",
            json!({"universe": [
                {"name": "BTC", "szDecimals": 5},
                {"name": "BTC", "szDecimals": 5}
            ]}),
        ),
    ];
    for (label, payload) in cases {
        let error =
            HyperliquidMeta::from_json(&payload).expect_err(&format!("{label} must be rejected"));
        assert!(
            matches!(error, GatewayError::Protocol(_)),
            "{label}: expected Protocol error, got {error:?}"
        );
    }
}
