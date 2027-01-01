#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use quant_backtest::{
    BacktestConfig, BacktestEngine, BacktestResult, FeeSchedule, OrderRequest, RiskLimits,
    ScriptedOrderStrategy, ScriptedTargetStrategy, SlippageConfig, StrategyAction,
};
use quant_core::{
    decimal_from_str, ContractSpec, EventTimestamps, FundingSchedule, InstrumentId, MarginMode,
    MarketType, OrderSide, OrderType, PerpetualDetails, PrecisionRule, PrecisionSpec, Price,
    Quantity, RiskParamSource, TimeInForce, TimestampNs, VenueId,
};
use quant_events::{
    Candle, EventEnvelope, FundingEvent, MarketEvent, OrderBookDelta, OrderBookLevel,
    OrderBookSnapshot, TickSide, TradeTick,
};

/// 8h-aligned UTC base (a multiple of 28_800_000 ms) so funding boundaries align.
pub const BASE_MS: i64 = 1_728_000_000_000;
pub const MS_NS: i128 = 1_000_000;

pub fn dec(value: &str) -> Decimal {
    decimal_from_str(value).expect("valid decimal")
}

pub fn price(value: &str) -> Price {
    Price::new(dec(value))
}

pub fn qty(value: &str) -> Quantity {
    Quantity::new(dec(value))
}

pub fn ts_ns(offset_ms: i64) -> i128 {
    i128::from(BASE_MS + offset_ms) * MS_NS
}

pub fn stamps(offset_ms: i64) -> EventTimestamps {
    let ns = ts_ns(offset_ms);
    let ts = TimestampNs::from_epoch_ns(ns);
    EventTimestamps::new(Some(ts), ts, ts, 0)
}

pub fn symbol(
    venue: &str,
    market_type: MarketType,
    base: &str,
    quote: &str,
    native: &str,
) -> InstrumentId {
    InstrumentId::new(
        VenueId::new(venue).expect("venue"),
        base,
        quote,
        market_type,
        native,
    )
    .expect("instrument")
}

pub fn spot_symbol() -> InstrumentId {
    symbol("binance", MarketType::Spot, "BTC", "USDT", "BTCUSDT")
}

pub fn perp_symbol() -> InstrumentId {
    symbol(
        "binance",
        MarketType::LinearPerpetual,
        "BTC",
        "USDT",
        "BTCUSDT",
    )
}

pub fn perp_symbol_on(venue: &str) -> InstrumentId {
    symbol(venue, MarketType::LinearPerpetual, "BTC", "USDT", "BTCUSDT")
}

pub fn spot_contract() -> ContractSpec {
    ContractSpec::new(
        spot_symbol(),
        PrecisionSpec {
            price: PrecisionRule::from_strs("0.01", None, None).expect("price"),
            quantity: PrecisionRule::from_strs("0.001", None, None).expect("quantity"),
            min_notional: None,
        },
        true,
        None,
    )
    .expect("contract")
}

pub fn spot_contract_with_min_notional(min_notional: &str) -> ContractSpec {
    ContractSpec::new(
        spot_symbol(),
        PrecisionSpec {
            price: PrecisionRule::from_strs("0.01", None, None).expect("price"),
            quantity: PrecisionRule::from_strs("0.001", None, None).expect("quantity"),
            min_notional: Some(dec(min_notional)),
        },
        true,
        None,
    )
    .expect("contract")
}

pub fn perp_contract_for(symbol: InstrumentId, multiplier: &str) -> ContractSpec {
    ContractSpec::new(
        symbol,
        PrecisionSpec {
            price: PrecisionRule::from_strs("0.01", None, None).expect("price"),
            quantity: PrecisionRule::from_strs("0.001", None, None).expect("quantity"),
            min_notional: None,
        },
        true,
        Some(
            PerpetualDetails::new(
                dec(multiplier),
                MarginMode::Cross,
                dec("20"),
                FundingSchedule::new(8, None).expect("funding"),
                dec("0.005"),
                dec("0.001"),
                RiskParamSource::Placeholder,
            )
            .expect("perpetual"),
        ),
    )
    .expect("contract")
}

pub fn perp_contract(multiplier: &str) -> ContractSpec {
    perp_contract_for(perp_symbol(), multiplier)
}

pub fn unlimited_risk() -> RiskLimits {
    RiskLimits {
        max_order_notional: None,
        max_total_notional_per_decision: None,
        daily_loss_limit: None,
        trading_halted: false,
        max_orders_per_decision: 100,
    }
}

pub fn zero_cost_config() -> BacktestConfig {
    BacktestConfig {
        fee_schedule: FeeSchedule {
            maker_fee_rate: Decimal::ZERO,
            taker_fee_rate: Decimal::ZERO,
        },
        slippage: SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        risk_limits: unlimited_risk(),
        funding_enabled: false,
        ..BacktestConfig::default()
    }
}

pub fn envelope(sequence: u64, stamps_ns: EventTimestamps, payload: MarketEvent) -> EventEnvelope {
    EventEnvelope::new(sequence, stamps_ns, payload).expect("envelope")
}

pub fn candle_payload(
    symbol: &InstrumentId,
    open_ms: i64,
    close_ms: i64,
    open: &str,
    high: &str,
    low: &str,
    close: &str,
    volume: &str,
) -> MarketEvent {
    MarketEvent::Candle(Candle {
        symbol: symbol.clone(),
        open_time: TimestampNs::from_epoch_ns(ts_ns(open_ms)),
        close_time: TimestampNs::from_epoch_ns(ts_ns(close_ms)),
        interval: "1h".into(),
        open: price(open),
        high: price(high),
        low: price(low),
        close: price(close),
        volume: qty(volume),
        quote_volume: None,
        trade_count: None,
        is_closed: true,
    })
}

pub fn candle_env(
    sequence: u64,
    symbol: &InstrumentId,
    open_ms: i64,
    close_ms: i64,
    open: &str,
    high: &str,
    low: &str,
    close: &str,
    volume: &str,
) -> EventEnvelope {
    envelope(
        sequence,
        stamps(close_ms),
        candle_payload(symbol, open_ms, close_ms, open, high, low, close, volume),
    )
}

pub fn flat_candle_env(
    sequence: u64,
    symbol: &InstrumentId,
    offset_ms: i64,
    price_str: &str,
) -> EventEnvelope {
    candle_env(
        sequence, symbol, offset_ms, offset_ms, price_str, price_str, price_str, price_str, "1000",
    )
}

pub fn trade_env(
    sequence: u64,
    symbol: &InstrumentId,
    offset_ms: i64,
    price_str: &str,
    quantity: &str,
    side: TickSide,
) -> EventEnvelope {
    envelope(
        sequence,
        stamps(offset_ms),
        MarketEvent::TradeTick(TradeTick {
            symbol: symbol.clone(),
            timestamp: stamps(offset_ms),
            price: price(price_str),
            quantity: qty(quantity),
            side,
            trade_id: format!("t-{sequence}"),
        }),
    )
}

pub fn funding_env(
    sequence: u64,
    symbol: &InstrumentId,
    offset_ms: i64,
    rate: &str,
) -> EventEnvelope {
    envelope(
        sequence,
        stamps(offset_ms),
        MarketEvent::FundingEvent(FundingEvent {
            symbol: symbol.clone(),
            timestamp: stamps(offset_ms),
            funding_rate: dec(rate),
            is_settled: true,
            next_funding_time: None,
        }),
    )
}

pub fn book_snapshot_payload(
    symbol: &InstrumentId,
    offset_ms: i64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    sequence: Option<u64>,
) -> MarketEvent {
    let levels = |side: &[(&str, &str)]| {
        side.iter()
            .map(|(p, q)| OrderBookLevel::new(price(p), qty(q)))
            .collect::<Vec<_>>()
    };
    MarketEvent::OrderBookSnapshot(
        OrderBookSnapshot::new(
            symbol.clone(),
            stamps(offset_ms),
            levels(bids),
            levels(asks),
            sequence,
        )
        .expect("snapshot"),
    )
}

pub fn book_snapshot_env(
    sequence: u64,
    symbol: &InstrumentId,
    offset_ms: i64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    book_sequence: Option<u64>,
) -> EventEnvelope {
    envelope(
        sequence,
        stamps(offset_ms),
        book_snapshot_payload(symbol, offset_ms, bids, asks, book_sequence),
    )
}

pub fn book_delta_payload(
    symbol: &InstrumentId,
    offset_ms: i64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    first_update_id: u64,
    last_update_id: u64,
    prev_update_id: u64,
) -> MarketEvent {
    let levels = |side: &[(&str, &str)]| {
        side.iter()
            .map(|(p, q)| OrderBookLevel::new(price(p), qty(q)))
            .collect::<Vec<_>>()
    };
    MarketEvent::OrderBookDelta(
        OrderBookDelta::new(
            symbol.clone(),
            stamps(offset_ms),
            levels(bids),
            levels(asks),
            first_update_id,
            last_update_id,
            prev_update_id,
        )
        .expect("delta"),
    )
}

pub fn book_delta_env(
    sequence: u64,
    symbol: &InstrumentId,
    offset_ms: i64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
    first_update_id: u64,
    last_update_id: u64,
    prev_update_id: u64,
) -> EventEnvelope {
    envelope(
        sequence,
        stamps(offset_ms),
        book_delta_payload(
            symbol,
            offset_ms,
            bids,
            asks,
            first_update_id,
            last_update_id,
            prev_update_id,
        ),
    )
}

pub fn target_engine(
    config: BacktestConfig,
    contracts: Vec<ContractSpec>,
    targets: &[(usize, &str)],
) -> BacktestEngine {
    let map: BTreeMap<usize, Decimal> = targets
        .iter()
        .map(|(index, target)| (*index, dec(target)))
        .collect();
    BacktestEngine::new(
        config,
        contracts,
        Box::new(ScriptedTargetStrategy::new(map)),
    )
    .expect("engine")
}

pub fn order_engine(
    config: BacktestConfig,
    contracts: Vec<ContractSpec>,
    orders: BTreeMap<usize, Vec<OrderRequest>>,
) -> BacktestEngine {
    BacktestEngine::new(
        config,
        contracts,
        Box::new(ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine")
}

pub fn market_order(symbol: &InstrumentId, side: OrderSide, quantity: &str) -> OrderRequest {
    OrderRequest::market(symbol.clone(), side, dec(quantity))
}

pub fn limit_order(
    symbol: &InstrumentId,
    side: OrderSide,
    quantity: &str,
    price_str: &str,
) -> OrderRequest {
    OrderRequest::limit(symbol.clone(), side, dec(quantity), dec(price_str))
}

pub fn order_action(request: OrderRequest) -> StrategyAction {
    StrategyAction::Order(request)
}

pub fn run(engine: BacktestEngine, events: Vec<EventEnvelope>) -> BacktestResult {
    engine.run(events).expect("backtest run")
}

pub fn limit_ioc(mut request: OrderRequest) -> OrderRequest {
    request.time_in_force = TimeInForce::Ioc;
    request
}

pub fn limit_fok(mut request: OrderRequest) -> OrderRequest {
    request.time_in_force = TimeInForce::Fok;
    request
}

pub fn market_with_type(
    symbol: &InstrumentId,
    side: OrderSide,
    quantity: &str,
    order_type: OrderType,
) -> OrderRequest {
    OrderRequest {
        symbol: symbol.clone(),
        side,
        order_type,
        quantity: dec(quantity),
        price: None,
        stop_price: None,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        pair_id: None,
        client_order_id: None,
    }
}
