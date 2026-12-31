//! Configuration validation, routing URL construction and protocol-error tests
//! for the Binance USD-M adapter.

use quant_binance::{
    depth_snapshot_from_rest, depth_to_delta, depth_weight, funding_event_from_mark_price,
    parse_ws_message, trade_to_tick, BinanceMarketData, BinanceRestClient, BinanceUsdmConfig,
    BinanceWsMessage, DepthUpdateEvent, MarkPriceEvent, MessageContext, TradePayload,
};
use quant_core::{
    decimal_from_str, EventTimestamps, InstrumentId, MarketType, TimestampNs, VenueId,
};
use quant_gateway::{
    GatewayConfig, GatewayError, HeartbeatConfig, QueueConfig, RateLimitConfig, ReconnectConfig,
};
use rust_decimal::Decimal;
use serde_json::json;

fn valid_config() -> BinanceUsdmConfig {
    BinanceUsdmConfig {
        gateway: GatewayConfig {
            queue: QueueConfig { capacity: 32 },
            reconnect: ReconnectConfig {
                initial_delay_ms: 10,
                max_delay_ms: 100,
                multiplier: 2,
                jitter_bps: 0,
                max_attempts: None,
            },
            heartbeat: HeartbeatConfig {
                ping_interval_ms: 100,
                stale_after_ms: 300,
                pong_timeout_ms: 100,
            },
            rest_rate_limit: RateLimitConfig {
                capacity: 100,
                refill_per_minute: 6_000,
            },
            max_message_bytes: 64 * 1024,
            max_buffered_deltas: 64,
            resnapshot_cooldown_ms: 0,
            read_timeout_ms: 2_000,
        },
        ..BinanceUsdmConfig::default()
    }
}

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
    let ts = TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts");
    MessageContext {
        receive_ts_ns: ts,
        processing_ts_ns: ts,
        monotonic_ns: 7,
    }
}

#[test]
fn defaults_are_public_and_valid() {
    let config = BinanceUsdmConfig::default();
    config.validate().expect("default config must validate");
    assert_eq!(config.rest_base_url, "https://fapi.binance.com");
    assert_eq!(config.ws_url, "wss://fstream.binance.com");
    assert_eq!(config.symbols, vec!["BTCUSDT".to_owned()]);
    assert_eq!(config.depth_speed, "100ms");
    assert!(config.include_trades && config.include_mark_price);
    assert!(config.ws_public_url.is_none() && config.ws_market_url.is_none());
    // Default endpoints are strictly public https/wss hosts.
    assert!(config.rest_base_url.starts_with("https://"));
    assert!(config.ws_url.starts_with("wss://"));
    BinanceMarketData::new(config).expect("valid config must construct the gateway");
}

#[test]
fn config_validation_rejects_bad_values() {
    let base = valid_config();

    let mut empty_symbols = base.clone();
    empty_symbols.symbols.clear();
    assert!(matches!(
        empty_symbols.validate(),
        Err(GatewayError::Config(_))
    ));
    assert!(matches!(
        BinanceMarketData::new(empty_symbols),
        Err(GatewayError::Config(_))
    ));

    let mut duplicate_symbols = base.clone();
    duplicate_symbols.symbols = vec!["BTCUSDT".into(), "btcusdt".into()];
    assert!(matches!(
        duplicate_symbols.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut empty_symbol = base.clone();
    empty_symbol.symbols = vec![String::new()];
    assert!(matches!(
        empty_symbol.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut bad_symbol_chars = base.clone();
    bad_symbol_chars.symbols = vec!["BTC-USDT".into()];
    assert!(matches!(
        bad_symbol_chars.validate(),
        Err(GatewayError::Config(_))
    ));

    for bad_rest in [
        "",
        "fapi.binance.com",
        "ftp://fapi.binance.com",
        "https://",
        "https://a b.com",
    ] {
        let mut config = base.clone();
        config.rest_base_url = bad_rest.into();
        assert!(
            matches!(config.validate(), Err(GatewayError::Config(_))),
            "rest_base_url {bad_rest:?} must be rejected"
        );
    }
    for bad_ws in [
        "",
        "fstream.binance.com",
        "https://fstream.binance.com",
        "wss://",
        "wss://a b.com",
    ] {
        let mut config = base.clone();
        config.ws_url = bad_ws.into();
        assert!(
            matches!(config.validate(), Err(GatewayError::Config(_))),
            "ws_url {bad_ws:?} must be rejected"
        );
    }
    let mut ws_with_query = base.clone();
    ws_with_query.ws_url =
        "wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms".into();
    assert!(matches!(
        ws_with_query.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut bad_override = base.clone();
    bad_override.ws_public_url = Some("https://fstream.binance.com/public".into());
    assert!(matches!(
        bad_override.validate(),
        Err(GatewayError::Config(_))
    ));
    let mut bad_market_override = base.clone();
    bad_market_override.ws_market_url = Some("ws://".into());
    assert!(matches!(
        bad_market_override.validate(),
        Err(GatewayError::Config(_))
    ));

    for bad_speed in ["", "50ms", "1000ms", "100MS"] {
        let mut config = base.clone();
        config.depth_speed = bad_speed.into();
        assert!(
            matches!(config.validate(), Err(GatewayError::Config(_))),
            "depth_speed {bad_speed:?} must be rejected"
        );
    }

    // Embedded gateway configuration errors propagate.
    let mut zero_queue = base.clone();
    zero_queue.gateway.queue.capacity = 0;
    assert!(matches!(
        zero_queue.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut zero_read_timeout = base.clone();
    zero_read_timeout.gateway.read_timeout_ms = 0;
    assert!(matches!(
        zero_read_timeout.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut zero_buffer = base.clone();
    zero_buffer.gateway.max_buffered_deltas = 0;
    assert!(matches!(
        zero_buffer.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut ping_not_below_stale = base.clone();
    ping_not_below_stale.gateway.heartbeat = HeartbeatConfig {
        ping_interval_ms: 300,
        stale_after_ms: 300,
        pong_timeout_ms: 100,
    };
    assert!(matches!(
        ping_not_below_stale.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut zero_attempts = base.clone();
    zero_attempts.gateway.reconnect.max_attempts = Some(0);
    assert!(matches!(
        zero_attempts.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut initial_above_max = base.clone();
    initial_above_max.gateway.reconnect.initial_delay_ms = 500;
    initial_above_max.gateway.reconnect.max_delay_ms = 100;
    assert!(matches!(
        initial_above_max.validate(),
        Err(GatewayError::Config(_))
    ));

    let mut zero_rate = base.clone();
    zero_rate.gateway.rest_rate_limit.capacity = 0;
    assert!(matches!(zero_rate.validate(), Err(GatewayError::Config(_))));

    // Valid overrides and test http/ws URLs are accepted.
    let mut overridden = base;
    overridden.ws_url = "ws://127.0.0.1:9000".into();
    overridden.ws_public_url = Some("ws://127.0.0.1:9001/public".into());
    overridden.ws_market_url = Some("ws://127.0.0.1:9002/market".into());
    overridden.rest_base_url = "http://127.0.0.1:9003".into();
    overridden.validate().expect("overrides must validate");
    assert_eq!(overridden.public_stream_url(), "ws://127.0.0.1:9001/public");
    assert_eq!(
        overridden.market_stream_url().as_deref(),
        Some("ws://127.0.0.1:9002/market")
    );
}

#[test]
fn stream_urls_are_routed_by_stream_group_and_lowercased() {
    let config = BinanceUsdmConfig {
        symbols: vec!["BTCUSDT".into(), "ETHUSDT".into()],
        ..BinanceUsdmConfig::default()
    };
    assert_eq!(
        config.public_stream_url(),
        "wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms/ethusdt@depth@100ms"
    );
    assert_eq!(config.combined_stream_url(), config.public_stream_url());
    assert_eq!(
        config.market_stream_url().as_deref(),
        Some(
            "wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s/ethusdt@aggTrade/ethusdt@markPrice@1s"
        )
    );
    // Public and market streams are never mixed on one connection URL.
    let public = config.public_stream_url();
    let market = config.market_stream_url().expect("market url");
    assert!(!public.contains("aggTrade") && !public.contains("markPrice"));
    assert!(!market.contains("depth"));
    assert!(public.contains("/public/stream"));
    assert!(market.contains("/market/stream"));
    assert!(!public.contains("BTCUSDT") && !market.contains("BTCUSDT"));

    let mut depth_only = config.clone();
    depth_only.include_trades = false;
    depth_only.include_mark_price = false;
    assert_eq!(depth_only.market_stream_url(), None);
    assert!(depth_only
        .public_stream_url()
        .contains("btcusdt@depth@100ms"));

    let mut trades_only = config.clone();
    trades_only.include_mark_price = false;
    assert_eq!(
        trades_only.market_stream_url().as_deref(),
        Some("wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/ethusdt@aggTrade")
    );

    let mut mark_only = config.clone();
    mark_only.include_trades = false;
    assert_eq!(
        mark_only.market_stream_url().as_deref(),
        Some(
            "wss://fstream.binance.com/market/stream?streams=btcusdt@markPrice@1s/ethusdt@markPrice@1s"
        )
    );

    let mut slow = config;
    slow.depth_speed = "250ms".into();
    assert!(slow.public_stream_url().contains("btcusdt@depth@250ms"));
}

#[test]
fn malformed_payloads_return_protocol_errors_instead_of_panicking() {
    let malformed_frames = [
        "",
        "null",
        "123",
        "\"depthUpdate\"",
        "[]",
        "{",
        "{}",
        r#"{"stream":"btcusdt@depth@100ms"}"#,
        r#"{"stream":"x","data":42}"#,
        r#"{"e":"depthUpdate"}"#,
        r#"{"e":"depthUpdate","E":"not-an-int","s":"BTCUSDT","U":1,"u":2,"b":[],"a":[]}"#,
        r#"{"e":"depthUpdate","E":1,"s":"BTCUSDT","U":1,"u":2,"b":"bad","a":[]}"#,
        r#"{"e":"depthUpdate","E":1,"s":"BTCUSDT","U":1,"u":2,"b":[["1"]],"a":[]}"#,
        r#"{"e":"depthUpdate","E":1,"s":"BTCUSDT","U":1,"u":2,"b":[[1,2]],"a":[]}"#,
        r#"{"e":"trade","E":1,"s":"BTCUSDT","p":"1","q":"1"}"#,
        r#"{"e":"trade","E":1,"s":"BTCUSDT","t":1,"p":"1","q":"1","m":"yes"}"#,
        r#"{"e":"aggTrade","E":1,"s":"BTCUSDT","p":"1","q":"1","m":false}"#,
        r#"{"e":"bookTicker","s":"BTCUSDT","b":"1"}"#,
        r#"{"e":"markPriceUpdate","E":1,"s":"BTCUSDT"}"#,
    ];
    for frame in malformed_frames {
        let error = parse_ws_message(frame).expect_err(&format!("frame must be rejected: {frame}"));
        assert!(
            matches!(error, GatewayError::Protocol(_)),
            "expected Protocol error for {frame:?}, got {error:?}"
        );
    }
}

#[test]
fn depth_delta_and_snapshot_inputs_are_strictly_validated() {
    let symbol = instrument();
    let base_depth = DepthUpdateEvent {
        event_time_ms: 1_700_000_000_000,
        transaction_time_ms: Some(1_700_000_000_000),
        symbol: "BTCUSDT".into(),
        first_update_id: 10,
        final_update_id: 12,
        prev_final_update_id: 9,
        bids: vec![("100.00".into(), "1".into())],
        asks: vec![],
    };
    assert!(depth_to_delta(&base_depth, &symbol, &ctx()).is_ok());

    let mut zero_price = base_depth.clone();
    zero_price.bids = vec![("0".into(), "1".into())];
    assert!(matches!(
        depth_to_delta(&zero_price, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));

    let mut negative_price = base_depth.clone();
    negative_price.asks = vec![("-1".into(), "1".into())];
    assert!(matches!(
        depth_to_delta(&negative_price, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));

    let mut bad_decimal = base_depth.clone();
    bad_decimal.bids = vec![("abc".into(), "1".into())];
    assert!(matches!(
        depth_to_delta(&bad_decimal, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));

    let mut zero_qty = base_depth.clone();
    zero_qty.bids = vec![("100.00".into(), "0".into())];
    let delta = depth_to_delta(&zero_qty, &symbol, &ctx()).expect("zero qty deletes a level");
    assert_eq!(delta.bids[0].quantity.value(), Decimal::ZERO);

    let mut inverted_range = base_depth.clone();
    inverted_range.first_update_id = 20;
    inverted_range.final_update_id = 10;
    assert!(depth_to_delta(&inverted_range, &symbol, &ctx()).is_err());

    let mut zero_first = base_depth;
    zero_first.first_update_id = 0;
    assert!(depth_to_delta(&zero_first, &symbol, &ctx()).is_err());

    // REST snapshot validation.
    let valid_snapshot = json!({
        "lastUpdateId": 42,
        "E": 1_700_000_000_000_u64,
        "bids": [["100.00", "1"], ["99.50", "0"], ["99.00", "2"]],
        "asks": [["101.00", "1"], ["100.50", "3"]]
    });
    let snapshot = depth_snapshot_from_rest(&valid_snapshot, &symbol, &ctx()).expect("snapshot");
    assert_eq!(snapshot.sequence, Some(42));
    // Zero-quantity levels are dropped; levels are sorted best-first.
    assert_eq!(snapshot.bids.len(), 2);
    assert_eq!(snapshot.bids[0].price.to_string(), "100.00");
    assert_eq!(snapshot.bids[1].price.to_string(), "99.00");
    assert_eq!(snapshot.asks[0].price.to_string(), "100.50");
    assert_eq!(
        snapshot
            .timestamp
            .exchange_ts_ns
            .expect("E used")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_000
    );
    // Unsorted input is sorted, duplicates are rejected by snapshot validation.
    let unsorted = json!({
        "lastUpdateId": 7,
        "bids": [["99.00", "1"], ["100.00", "1"]],
        "asks": [["102.00", "1"], ["101.00", "1"]]
    });
    let snapshot = depth_snapshot_from_rest(&unsorted, &symbol, &ctx()).expect("sorted snapshot");
    assert_eq!(snapshot.bids[0].price.to_string(), "100.00");
    assert_eq!(snapshot.asks[0].price.to_string(), "101.00");
    assert!(snapshot.timestamp.exchange_ts_ns.is_none());

    let duplicate = json!({"lastUpdateId": 1, "bids": [["100.00", "1"], ["100.00", "2"]], "asks": [["101.00", "1"]]});
    assert!(depth_snapshot_from_rest(&duplicate, &symbol, &ctx()).is_err());
    let missing_id = json!({"bids": [], "asks": []});
    assert!(matches!(
        depth_snapshot_from_rest(&missing_id, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));
    let negative_qty = json!({"lastUpdateId": 1, "bids": [["100.00", "-1"]], "asks": []});
    assert!(matches!(
        depth_snapshot_from_rest(&negative_qty, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));
    let zero_price = json!({"lastUpdateId": 1, "bids": [["0", "1"]], "asks": []});
    assert!(matches!(
        depth_snapshot_from_rest(&zero_price, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));
    let bad_level_shape = json!({"lastUpdateId": 1, "bids": [["100.00"]], "asks": []});
    assert!(matches!(
        depth_snapshot_from_rest(&bad_level_shape, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));
}

#[test]
fn trade_and_mark_price_conversions_follow_official_semantics() {
    let symbol = instrument();
    let buy_tick = TradePayload {
        event_type: "aggTrade".into(),
        event_time_ms: 1_700_000_000_500,
        trade_time_ms: Some(1_700_000_000_400),
        symbol: "BTCUSDT".into(),
        price: "50000.10".into(),
        quantity: "0.25".into(),
        trade_id: "261892".into(),
        is_buyer_maker: false,
        is_agg_trade: true,
    };
    let tick = trade_to_tick(&buy_tick, &symbol, &ctx()).expect("buy tick");
    assert_eq!(tick.side, quant_events::TickSide::Buy);
    assert_eq!(tick.trade_id, "261892");
    assert_eq!(
        tick.price.value(),
        decimal_from_str("50000.10").expect("dec")
    );
    assert_eq!(
        tick.quantity.value(),
        decimal_from_str("0.25").expect("dec")
    );
    assert_eq!(
        tick.timestamp
            .exchange_ts_ns
            .expect("exchange")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_400,
        "trade time T is preferred over event time E"
    );

    let sell_tick = TradePayload {
        is_buyer_maker: true,
        trade_time_ms: None,
        ..buy_tick.clone()
    };
    let tick = trade_to_tick(&sell_tick, &symbol, &ctx()).expect("sell tick");
    assert_eq!(tick.side, quant_events::TickSide::Sell);
    assert_eq!(
        tick.timestamp
            .exchange_ts_ns
            .expect("exchange")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_500,
        "event time E is the fallback when T is absent"
    );

    for (price, qty) in [
        ("0", "1"),
        ("-1", "1"),
        ("50000", "0"),
        ("50000", "-0.1"),
        ("abc", "1"),
    ] {
        let bad = TradePayload {
            price: price.into(),
            quantity: qty.into(),
            ..buy_tick.clone()
        };
        assert!(
            matches!(
                trade_to_tick(&bad, &symbol, &ctx()),
                Err(GatewayError::Protocol(_))
            ),
            "price={price} qty={qty} must be rejected"
        );
    }

    // markPriceUpdate → unsettled FundingEvent; T is next funding time.
    let mark: BinanceWsMessage = parse_ws_message(
        r#"{"e":"markPriceUpdate","E":1700000000100,"s":"BTCUSDT","p":"51000.00000000","i":"51020.0","P":"51030.0","r":"0.00010000","T":1700000400000,"ap":"50990.0","st":1}"#,
    )
    .expect("markPriceUpdate with extra fields must parse");
    let BinanceWsMessage::MarkPrice(mark_event) = mark else {
        panic!("expected MarkPrice");
    };
    let funding = funding_event_from_mark_price(&mark_event, &symbol, &ctx()).expect("funding");
    assert!(
        !funding.is_settled,
        "live mark-price funding is not settled"
    );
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
    assert_eq!(
        funding
            .timestamp
            .exchange_ts_ns
            .expect("exchange")
            .epoch_ms()
            .expect("ms"),
        1_700_000_000_100
    );

    let missing_rate = MarkPriceEvent {
        event_time_ms: 1_700_000_000_000,
        symbol: "BTCUSDT".into(),
        mark_price: "51000.0".into(),
        index_price: None,
        funding_rate: None,
        next_funding_time_ms: None,
    };
    assert!(matches!(
        funding_event_from_mark_price(&missing_rate, &symbol, &ctx()),
        Err(GatewayError::Protocol(_))
    ));

    // aggTrade with real extra fields (nq, st) parses; trade_id comes from `a`.
    let agg: BinanceWsMessage = parse_ws_message(
        r#"{"e":"aggTrade","E":1700000000000,"T":1700000000000,"s":"BTCUSDT","a":261892,"p":"51000.00","q":"0.002","f":100,"l":102,"m":true,"nq":"0.002","st":1}"#,
    )
    .expect("aggTrade must parse");
    let BinanceWsMessage::Trade(payload) = agg else {
        panic!("expected Trade");
    };
    assert_eq!(payload.trade_id, "261892");
    assert!(payload.is_buyer_maker && payload.is_agg_trade);
    assert_eq!(payload.event_type, "aggTrade");
    let tick = trade_to_tick(&payload, &symbol, &ctx()).expect("agg tick");
    assert_eq!(tick.side, quant_events::TickSide::Sell);
}

#[test]
fn message_context_captures_and_widens_milliseconds_exactly() {
    let ctx = MessageContext::capture().expect("capture timestamps");
    assert!(ctx.receive_ts_ns.epoch_ns() > 0);
    assert!(ctx.processing_ts_ns.epoch_ns() >= ctx.receive_ts_ns.epoch_ns());

    let stamps = ctx.timestamps(1_700_000_000_123).expect("timestamps");
    stamps.validate().expect("valid timestamps");
    let exchange = stamps.exchange_ts_ns.expect("exchange base");
    assert_eq!(exchange.epoch_ns(), 1_700_000_000_123_i128 * 1_000_000);
    assert_eq!(exchange.epoch_ms().expect("exact ms"), 1_700_000_000_123);
    assert_eq!(stamps.receive_ts_ns, ctx.receive_ts_ns);
    assert_eq!(stamps.processing_ts_ns, ctx.processing_ts_ns);
    assert_eq!(stamps.monotonic_ns, ctx.monotonic_ns);

    let without = ctx.timestamps_without_exchange().expect("no exchange ts");
    assert!(without.exchange_ts_ns.is_none());
    without.validate().expect("valid without exchange base");

    // Negative or non-positive exchange times cannot pass validation.
    let error = ctx.timestamps(-5).expect_err("negative exchange time");
    assert!(matches!(
        error,
        GatewayError::Quant(_) | GatewayError::Protocol(_)
    ));

    // Zero local clocks fail validation rather than being silently accepted.
    let mut zero_ctx = ctx;
    zero_ctx.receive_ts_ns = TimestampNs::from_epoch_ns(0);
    assert!(zero_ctx.timestamps(1_700_000_000_000).is_err());
    let _ = EventTimestamps::new(None, ctx.receive_ts_ns, ctx.processing_ts_ns, 0);
}

#[test]
fn depth_weights_and_rest_client_inputs_match_official_table() {
    assert_eq!(depth_weight(5).expect("limit 5"), 2);
    assert_eq!(depth_weight(10).expect("limit 10"), 2);
    assert_eq!(depth_weight(20).expect("limit 20"), 2);
    assert_eq!(depth_weight(50).expect("limit 50"), 2);
    assert_eq!(depth_weight(100).expect("limit 100"), 5);
    assert_eq!(depth_weight(500).expect("limit 500"), 10);
    assert_eq!(depth_weight(1_000).expect("limit 1000"), 20);
    for bad in [0, 1, 6, 51, 101, 999, 2_000] {
        assert!(matches!(depth_weight(bad), Err(GatewayError::Config(_))));
    }

    // Invalid limits/symbols and base URLs fail before any network I/O.
    let gateway = valid_config().gateway;
    assert!(matches!(
        BinanceRestClient::new("wss://fstream.binance.com", &gateway),
        Err(GatewayError::Config(_))
    ));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut client =
        BinanceRestClient::new("http://127.0.0.1:1", &gateway).expect("client construction");
    for limit in [0_u32, 4, 7, 99, 101, 499, 1_001, 10_000] {
        let error = runtime
            .block_on(client.depth("BTCUSDT", limit))
            .expect_err("invalid limit must be rejected");
        assert!(
            matches!(error, GatewayError::Config(_)),
            "limit {limit}: {error:?}"
        );
    }
    assert!(matches!(
        runtime.block_on(client.depth("", 1000)),
        Err(GatewayError::Config(_))
    ));
    assert!(matches!(
        runtime.block_on(client.depth("BTC/USDT", 1000)),
        Err(GatewayError::Config(_))
    ));
    assert!(matches!(
        runtime.block_on(client.premium_index("")),
        Err(GatewayError::Config(_))
    ));
}
