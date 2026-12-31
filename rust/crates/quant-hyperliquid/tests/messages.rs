use quant_core::{decimal_from_str, EventTimestamps};
use quant_events::{MarketEvent, TickSide};
use quant_gateway::GatewayError;
use quant_hyperliquid::{
    active_asset_ctx_to_funding, l2book_to_snapshot, normalize_perp_coin, parse_ws_message,
    rest_l2book_to_snapshot, trade_to_tick, ActiveAssetCtxMessage, AssetCtx, HyperliquidWsMessage,
    L2BookLevel, L2BookMessage, MessageContext, TradeMessage,
};
use serde_json::json;

fn btc() -> quant_core::InstrumentId {
    normalize_perp_coin("BTC").expect("BTC")
}

fn dec(value: &str) -> rust_decimal::Decimal {
    decimal_from_str(value).expect("valid decimal")
}

fn sample_ctx() -> AssetCtx {
    AssetCtx {
        funding: Some("0.0000125".into()),
        open_interest: Some("54353.9917".into()),
        prev_day_px: Some("48616.0".into()),
        day_ntl_vlm: Some("3944928526.5995426178".into()),
        premium: Some("-0.0001393991".into()),
        oracle_px: Some("50932.9".into()),
        mark_px: Some("50922.0".into()),
        mid_px: Some("50921.5".into()),
        impact_pxs: vec!["50921.0".into(), "50925.8".into()],
        day_base_vlm: Some("78923.97632".into()),
    }
}

#[test]
fn subscription_response_and_pong_frames_parse() {
    let ack = parse_ws_message(
        r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC","nSigFigs":null,"mantissa":null,"fast":false}}}"#,
    )
    .expect("subscriptionResponse parses");
    assert_eq!(
        ack,
        HyperliquidWsMessage::SubscriptionResponse {
            subscription_type: "l2Book".into(),
            coin: Some("BTC".into()),
        }
    );

    let ack_no_coin = parse_ws_message(
        r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades"}}}"#,
    )
    .expect("coin-less ack parses");
    assert_eq!(
        ack_no_coin,
        HyperliquidWsMessage::SubscriptionResponse {
            subscription_type: "trades".into(),
            coin: None,
        }
    );

    assert_eq!(
        parse_ws_message(r#"{"channel":"pong"}"#).expect("pong parses"),
        HyperliquidWsMessage::Pong
    );
}

#[test]
fn error_and_unknown_channels_are_classified() {
    let text_error = parse_ws_message(
        r#"{"channel":"error","data":"Error parsing JSON into valid websocket request"}"#,
    )
    .expect("error frame parses");
    assert_eq!(
        text_error,
        HyperliquidWsMessage::Error("Error parsing JSON into valid websocket request".into())
    );

    let object_error = parse_ws_message(
        r#"{"channel":"error","data":{"code":3,"message":"too many subscriptions"}}"#,
    )
    .expect("object error frame parses");
    match object_error {
        HyperliquidWsMessage::Error(detail) => {
            assert!(
                detail.contains("too many subscriptions"),
                "detail: {detail}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }

    let missing_data = parse_ws_message(r#"{"channel":"error"}"#).expect("bare error frame parses");
    assert!(matches!(missing_data, HyperliquidWsMessage::Error(_)));

    assert_eq!(
        parse_ws_message(r#"{"channel":"allMids","data":{"mids":{"BTC":"1"}}}"#)
            .expect("unknown channel is not a parse failure"),
        HyperliquidWsMessage::Unknown {
            channel: "allMids".into()
        }
    );
}

#[test]
fn protocol_violations_are_rejected() {
    let bad_frames = [
        "",
        "not json",
        "[]",
        "123",
        "{}",
        r#"{"data":{}}"#,
        r#"{"channel":42}"#,
        r#"{"channel":"l2Book"}"#,
        r#"{"channel":"l2Book","data":{"coin":"BTC","time":1,"levels":[[{"px":"1","sz":"1","n":1}]]}}"#,
        r#"{"channel":"l2Book","data":{"coin":"BTC","levels":[[],[]]}}"#,
        r#"{"channel":"l2Book","data":{"coin":"BTC","time":1,"levels":[[{"px":1,"sz":"1","n":1}],[]]}}"#,
        r#"{"channel":"l2Book","data":{"coin":"BTC","time":1,"levels":[[{"px":"1"}],[]]}}"#,
        r#"{"channel":"trades","data":{}}"#,
        r#"{"channel":"trades","data":[{"coin":"BTC"}]}"#,
        r#"{"channel":"trades","data":[{"coin":"BTC","side":"B","px":"1","sz":"1","time":1,"hash":"0x","tid":-1,"users":[]}]}"#,
        r#"{"channel":"activeAssetCtx","data":{"coin":"BTC"}}"#,
        r#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":[]}}"#,
        r#"{"channel":"subscriptionResponse","data":{}}"#,
    ];
    for frame in bad_frames {
        let error = parse_ws_message(frame).expect_err(&format!(
            "frame must be rejected as Protocol error: {frame}"
        ));
        assert!(
            matches!(error, GatewayError::Protocol(_)),
            "frame {frame}: expected Protocol error, got {error:?}"
        );
    }
}

#[test]
fn l2book_levels_are_sorted_and_zero_size_levels_dropped() {
    let message = L2BookMessage {
        coin: "BTC".into(),
        time_ms: 1_700_000_000_000,
        bids: vec![
            L2BookLevel {
                px: "100.0".into(),
                sz: "1.0".into(),
                n: 1,
            },
            L2BookLevel {
                px: "102.0".into(),
                sz: "0".into(),
                n: 0,
            },
            L2BookLevel {
                px: "101.0".into(),
                sz: "2.0".into(),
                n: 2,
            },
        ],
        asks: vec![
            L2BookLevel {
                px: "105.0".into(),
                sz: "1.0".into(),
                n: 1,
            },
            L2BookLevel {
                px: "104.0".into(),
                sz: "0.000".into(),
                n: 0,
            },
            L2BookLevel {
                px: "103.5".into(),
                sz: "1.0".into(),
                n: 1,
            },
        ],
    };
    let snapshot = l2book_to_snapshot(&message, &btc(), &MessageContext)
        .expect("snapshot converts after sorting");
    snapshot.validate().expect("snapshot invariants");
    assert!(snapshot.is_snapshot);
    assert_eq!(snapshot.sequence, None);
    let bid_prices: Vec<_> = snapshot.bids.iter().map(|l| l.price.value()).collect();
    assert_eq!(bid_prices, vec![dec("101.0"), dec("100.0")]);
    let ask_prices: Vec<_> = snapshot.asks.iter().map(|l| l.price.value()).collect();
    assert_eq!(ask_prices, vec![dec("103.5"), dec("105.0")]);
    let exchange_ms = snapshot
        .timestamp
        .exchange_ts_ns
        .expect("exchange timestamp present")
        .epoch_ms()
        .expect("ms precision");
    assert_eq!(exchange_ms, 1_700_000_000_000);
    assert_eq!(
        snapshot.timestamp.receive_ts_ns,
        snapshot.timestamp.processing_ts_ns
    );
    assert_ne!(snapshot.timestamp.monotonic_ns, 0);
}

#[test]
fn l2book_rejects_bad_levels_and_mismatched_coin() {
    let symbol = btc();
    let base = L2BookMessage {
        coin: "BTC".into(),
        time_ms: 1_700_000_000_000,
        bids: vec![L2BookLevel {
            px: "100".into(),
            sz: "1".into(),
            n: 1,
        }],
        asks: vec![L2BookLevel {
            px: "101".into(),
            sz: "1".into(),
            n: 1,
        }],
    };

    let mut other_coin = base.clone();
    other_coin.coin = "ETH".into();
    assert!(matches!(
        l2book_to_snapshot(&other_coin, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut negative_size = base.clone();
    negative_size.bids[0].sz = "-1".into();
    assert!(matches!(
        l2book_to_snapshot(&negative_size, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut zero_price = base.clone();
    zero_price.asks[0].px = "0".into();
    assert!(matches!(
        l2book_to_snapshot(&zero_price, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut float_noise = base.clone();
    float_noise.bids[0].px = "100.0 + 0.1".into();
    assert!(matches!(
        l2book_to_snapshot(&float_noise, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut duplicate_price = base.clone();
    duplicate_price.bids.push(L2BookLevel {
        px: "100".into(),
        sz: "2".into(),
        n: 1,
    });
    assert!(l2book_to_snapshot(&duplicate_price, &symbol, &MessageContext).is_err());

    let mut crossed_ok = base;
    crossed_ok.bids[0].px = "105".into();
    let crossed = l2book_to_snapshot(&crossed_ok, &symbol, &MessageContext)
        .expect("conversion sorts but does not judge crossed books");
    assert_eq!(crossed.best_bid().expect("bid").price.value(), dec("105"));
}

#[test]
fn trades_map_side_and_ids_without_guessing() {
    let symbol = btc();
    let buy = TradeMessage {
        coin: "BTC".into(),
        side: "B".into(),
        px: "50894.0".into(),
        sz: "0.08561".into(),
        time_ms: 1_700_000_000_123,
        hash: "0xabc".into(),
        tid: 440_226_937_226_034,
        users: vec!["0xbuyer".into(), "0xseller".into()],
    };
    let tick = trade_to_tick(&buy, &symbol, &MessageContext).expect("buy trade converts");
    assert_eq!(tick.side, TickSide::Buy);
    assert_eq!(tick.trade_id, "440226937226034");
    assert_eq!(tick.price.value(), dec("50894.0"));
    assert_eq!(tick.quantity.value(), dec("0.08561"));
    assert_eq!(tick.symbol, symbol);
    assert_eq!(
        tick.timestamp
            .exchange_ts_ns
            .expect("exchange ts")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_123
    );
    MarketEvent::TradeTick(tick).validate().expect("tick valid");

    let mut sell = buy.clone();
    sell.side = "A".into();
    let tick = trade_to_tick(&sell, &symbol, &MessageContext).expect("sell trade converts");
    assert_eq!(tick.side, TickSide::Sell);

    for side in ["S", "b", "a", "", "BID"] {
        let mut unknown = buy.clone();
        unknown.side = side.into();
        let error = trade_to_tick(&unknown, &symbol, &MessageContext)
            .expect_err("unknown side must not be guessed");
        assert!(
            matches!(error, GatewayError::Protocol(_)),
            "side {side:?}: {error:?}"
        );
    }

    let mut wrong_coin = buy.clone();
    wrong_coin.coin = "ETH".into();
    assert!(matches!(
        trade_to_tick(&wrong_coin, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut zero_size = buy.clone();
    zero_size.sz = "0".into();
    assert!(matches!(
        trade_to_tick(&zero_size, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut negative_price = buy;
    negative_price.px = "-1".into();
    assert!(matches!(
        trade_to_tick(&negative_price, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));
}

#[test]
fn active_asset_ctx_converts_to_unsettled_funding_event() {
    let symbol = btc();
    let message = ActiveAssetCtxMessage {
        coin: "BTC".into(),
        ctx: sample_ctx(),
    };
    let before = EventTimestamps::capture_without_exchange_ts().expect("clock");
    let event = active_asset_ctx_to_funding(&message, &symbol, &MessageContext)
        .expect("funding event converts");
    assert_eq!(event.symbol, symbol);
    assert_eq!(event.funding_rate, dec("0.0000125"));
    assert!(
        !event.is_settled,
        "activeAssetCtx funding is predicted, not settled"
    );
    assert_eq!(event.next_funding_time, None);
    assert_eq!(event.timestamp.exchange_ts_ns, None);
    assert!(event.timestamp.receive_ts_ns >= before.receive_ts_ns);
    MarketEvent::FundingEvent(event)
        .validate()
        .expect("funding valid");

    let mut negative = message.clone();
    negative.ctx.funding = Some("-0.00025".into());
    let event = active_asset_ctx_to_funding(&negative, &symbol, &MessageContext)
        .expect("negative funding converts");
    assert_eq!(event.funding_rate, dec("-0.00025"));

    let mut missing = message.clone();
    missing.ctx.funding = None;
    let error = active_asset_ctx_to_funding(&missing, &symbol, &MessageContext)
        .expect_err("missing funding must be a protocol error");
    assert!(matches!(error, GatewayError::Protocol(_)));

    let mut garbage = message.clone();
    garbage.ctx.funding = Some("not-a-number".into());
    assert!(matches!(
        active_asset_ctx_to_funding(&garbage, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    let mut other_coin = message;
    other_coin.coin = "ETH".into();
    assert!(matches!(
        active_asset_ctx_to_funding(&other_coin, &symbol, &MessageContext),
        Err(GatewayError::Protocol(_))
    ));
}

#[test]
fn active_asset_ctx_parser_tolerates_missing_and_null_optional_fields() {
    // Official docs: activeAssetCtx ctx lacks premium/impactPxs/dayBaseVlm and
    // nullable fields such as midPx may be absent or null.
    let frame = json!({
        "channel": "activeAssetCtx",
        "data": {
            "coin": "BTC",
            "ctx": {
                "funding": "0.0000125",
                "openInterest": "54356.13602",
                "prevDayPx": "48616.0",
                "dayNtlVlm": "3944669333.8718523979",
                "oraclePx": "50908.8",
                "markPx": "50895.0",
                "midPx": null
            }
        }
    });
    let parsed = parse_ws_message(&frame.to_string()).expect("minimal ctx parses");
    let HyperliquidWsMessage::ActiveAssetCtx(message) = parsed else {
        panic!("expected ActiveAssetCtx, got {parsed:?}");
    };
    assert_eq!(message.coin, "BTC");
    assert_eq!(message.ctx.funding.as_deref(), Some("0.0000125"));
    assert_eq!(message.ctx.mark_px.as_deref(), Some("50895.0"));
    assert_eq!(message.ctx.oracle_px.as_deref(), Some("50908.8"));
    assert_eq!(message.ctx.mid_px, None);
    assert_eq!(message.ctx.premium, None);
    assert!(message.ctx.impact_pxs.is_empty());
    assert_eq!(message.ctx.day_base_vlm, None);
    let event = active_asset_ctx_to_funding(&message, &btc(), &MessageContext)
        .expect("minimal ctx still yields funding");
    assert_eq!(event.funding_rate, dec("0.0000125"));

    // Even the base fields are tolerated as null at parse time; conversion
    // then reports a protocol error instead of panicking.
    let sparse = json!({
        "channel": "activeAssetCtx",
        "data": {"coin": "BTC", "ctx": {"funding": null, "markPx": null}}
    });
    let parsed = parse_ws_message(&sparse.to_string()).expect("null base fields parse");
    let HyperliquidWsMessage::ActiveAssetCtx(message) = parsed else {
        panic!("expected ActiveAssetCtx, got {parsed:?}");
    };
    assert_eq!(message.ctx.funding, None);
    assert!(matches!(
        active_asset_ctx_to_funding(&message, &btc(), &MessageContext),
        Err(GatewayError::Protocol(_))
    ));

    // Wrongly typed fields are rejected at parse time.
    let wrong_type = json!({
        "channel": "activeAssetCtx",
        "data": {"coin": "BTC", "ctx": {"funding": 0.0001}}
    });
    assert!(matches!(
        parse_ws_message(&wrong_type.to_string()),
        Err(GatewayError::Protocol(_))
    ));
    let wrong_impact = json!({
        "channel": "activeAssetCtx",
        "data": {"coin": "BTC", "ctx": {"funding": "0.0001", "impactPxs": "50921.0"}}
    });
    assert!(matches!(
        parse_ws_message(&wrong_impact.to_string()),
        Err(GatewayError::Protocol(_))
    ));
}

#[test]
fn trades_frame_parses_array_into_trades_message() {
    let frame = json!({
        "channel": "trades",
        "data": [
            {"coin":"BTC","side":"B","px":"50894.0","sz":"0.1","time":1798722706148_i64,"hash":"0x1","tid":11,"users":["0xa","0xb"]},
            {"coin":"BTC","side":"A","px":"50893.5","sz":"0.2","time":1798722706149_i64,"hash":"0x2","tid":12,"users":["0xc","0xd"]}
        ]
    });
    let parsed = parse_ws_message(&frame.to_string()).expect("trades array parses");
    let HyperliquidWsMessage::Trades(trades) = parsed else {
        panic!("expected Trades, got {parsed:?}");
    };
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0].side, "B");
    assert_eq!(trades[0].tid, 11);
    assert_eq!(trades[0].users, vec!["0xa".to_owned(), "0xb".to_owned()]);
    assert_eq!(trades[1].side, "A");
    assert_eq!(trades[1].time_ms, 1_798_722_706_149);

    let empty = parse_ws_message(r#"{"channel":"trades","data":[]}"#).expect("empty trades parses");
    assert_eq!(empty, HyperliquidWsMessage::Trades(Vec::new()));
}

#[test]
fn rest_l2book_document_converts_like_ws_l2book() {
    let document = json!({
        "coin": "BTC",
        "time": 1_700_000_000_000_i64,
        "levels": [
            [{"px": "99.0", "sz": "2.0", "n": 5}, {"px": "100.0", "sz": "1.0", "n": 3}],
            [{"px": "102.0", "sz": "1.5", "n": 2}, {"px": "101.0", "sz": "4.0", "n": 1}]
        ]
    });
    let snapshot =
        rest_l2book_to_snapshot(&document, &btc(), &MessageContext).expect("REST l2Book converts");
    assert_eq!(snapshot.bids.len(), 2);
    assert_eq!(snapshot.bids[0].price.value(), dec("100.0"));
    assert_eq!(snapshot.bids[0].quantity.value(), dec("1.0"));
    assert_eq!(snapshot.asks[0].price.value(), dec("101.0"));
    assert_eq!(snapshot.sequence, None);
    assert!(snapshot.is_snapshot);

    let mismatched = json!({"coin": "ETH", "time": 1, "levels": [[], []]});
    assert!(matches!(
        rest_l2book_to_snapshot(&mismatched, &btc(), &MessageContext),
        Err(GatewayError::Protocol(_))
    ));
}
