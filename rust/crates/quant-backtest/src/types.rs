//! Public request/response types of the backtest engine.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use quant_core::{InstrumentId, OrderSide, OrderStatus, OrderType, TimeInForce};

use crate::metrics::BacktestMetrics;

fn default_order_type() -> OrderType {
    OrderType::Market
}

fn default_time_in_force() -> TimeInForce {
    TimeInForce::Gtc
}

/// A strategy's order request, before engine validation, risk checks, latency and
/// execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRequest {
    /// Instrument to trade.
    pub symbol: InstrumentId,
    /// Buy or sell.
    pub side: OrderSide,
    /// Market or limit.
    #[serde(default = "default_order_type")]
    pub order_type: OrderType,
    /// Requested positive quantity (before symbol quantity-step rounding).
    pub quantity: Decimal,
    /// Limit price (required for `Limit` orders, ignored for `Market`).
    #[serde(default)]
    pub price: Option<Decimal>,
    /// Optional stop trigger price. When set, the order waits until the market
    /// trades/reaches `stop_price` (buy stop: `high`/trade price `>= stop_price`;
    /// sell stop: `low`/trade price `<= stop_price`) and is then executed as its
    /// `order_type` (stop-market or stop-limit). Only GTC is supported for stop
    /// orders; quantity steps, costs, queue position and TTL apply as usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_price: Option<Decimal>,
    /// Time in force (`Gtc`, `Ioc`, `Fok`).
    #[serde(default = "default_time_in_force")]
    pub time_in_force: TimeInForce,
    /// Reject/cancel behavior that prevents opening or increasing a position.
    #[serde(default)]
    pub reduce_only: bool,
    /// Optional identifier linking two legs of a cross-venue pair trade.
    #[serde(default)]
    pub pair_id: Option<String>,
    /// Optional client order id (defaults to `bt-<order_id>`).
    #[serde(default)]
    pub client_order_id: Option<String>,
}

impl OrderRequest {
    /// Market order (GTC marker is treated as immediate-or-cancel for market orders).
    #[must_use]
    pub fn market(symbol: InstrumentId, side: OrderSide, quantity: Decimal) -> Self {
        Self {
            symbol,
            side,
            order_type: OrderType::Market,
            quantity,
            price: None,
            stop_price: None,
            time_in_force: TimeInForce::Gtc,
            reduce_only: false,
            pair_id: None,
            client_order_id: None,
        }
    }

    /// Limit order at `price`.
    #[must_use]
    pub fn limit(symbol: InstrumentId, side: OrderSide, quantity: Decimal, price: Decimal) -> Self {
        Self {
            symbol,
            side,
            order_type: OrderType::Limit,
            quantity,
            price: Some(price),
            stop_price: None,
            time_in_force: TimeInForce::Gtc,
            reduce_only: false,
            pair_id: None,
            client_order_id: None,
        }
    }

    /// Set time in force.
    #[must_use]
    pub const fn with_time_in_force(mut self, time_in_force: TimeInForce) -> Self {
        self.time_in_force = time_in_force;
        self
    }

    /// Attach a stop trigger price (stop-market for market orders, stop-limit for
    /// limit orders).
    #[must_use]
    pub const fn with_stop_price(mut self, stop_price: Decimal) -> Self {
        self.stop_price = Some(stop_price);
        self
    }

    /// Mark the order reduce-only.
    #[must_use]
    pub const fn with_reduce_only(mut self, reduce_only: bool) -> Self {
        self.reduce_only = reduce_only;
        self
    }

    /// Link this order to another leg via `pair_id`.
    #[must_use]
    pub fn with_pair_id(mut self, pair_id: impl Into<String>) -> Self {
        self.pair_id = Some(pair_id.into());
        self
    }

    /// Set an explicit client order id.
    #[must_use]
    pub fn with_client_order_id(mut self, client_order_id: impl Into<String>) -> Self {
        self.client_order_id = Some(client_order_id.into());
        self
    }
}

/// One decision produced by a [`crate::Strategy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrategyAction {
    /// Submit a concrete order request.
    Order(OrderRequest),
    /// Request a target absolute position; the engine converts the difference to a
    /// market order (skipping dust deltas `<= min_delta_quantity`).
    Target {
        /// Instrument whose position should be moved.
        symbol: InstrumentId,
        /// Desired signed absolute quantity (positive long, negative short, zero flat).
        target_quantity: Decimal,
    },
    /// Cancel matching working orders (including orders that have not arrived yet
    /// and untriggered stop orders). All provided filters are ANDed; when every
    /// filter is `None`, every working order is canceled. Non-matching filters are
    /// a no-op (no warning, no synthetic order report).
    Cancel {
        /// Match an engine-assigned order id.
        order_id: Option<u64>,
        /// Match the client order id shown on the order report.
        client_order_id: Option<String>,
        /// Match all working orders for this instrument.
        symbol: Option<InstrumentId>,
    },
}

/// Kind of simulated execution record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillKind {
    /// Trade fill from an order.
    Trade,
    /// Periodic perpetual funding settlement.
    Funding,
    /// Forced liquidation of a position.
    Liquidation,
}

/// One simulated execution: a trade fill, a funding settlement or a liquidation.
///
/// Rejected orders are **not** fills; they appear in [`OrderReport`] entries with a
/// rejection reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    /// Deterministic sequential fill id starting at 1.
    pub fill_id: u64,
    /// Trade, funding or liquidation.
    pub kind: FillKind,
    /// Originating order id for trade/liquidation fills (`None` for funding).
    pub order_id: Option<u64>,
    /// Optional cross-venue pair id copied from the order request.
    pub pair_id: Option<String>,
    /// Instrument.
    pub symbol: InstrumentId,
    /// Execution/settlement timestamp in canonical UTC nanoseconds.
    pub ts_ns: i128,
    /// Side (`None` for funding settlements).
    pub side: Option<OrderSide>,
    /// Executed quantity (absolute for funding settlements).
    pub quantity: Decimal,
    /// Fill price (mark price for funding/liquidation).
    pub price: Decimal,
    /// Fee charged (maker/taker fee for trades, liquidation fee for liquidations).
    pub fee: Decimal,
    /// Realized PnL released by this fill (negative payment for funding).
    pub realized_pnl: Decimal,
    /// Whether the trade fill was a maker (resting limit) fill.
    pub is_maker: bool,
    /// Order submission timestamp (if the fill came from an order).
    pub submitted_at_ns: Option<i128>,
    /// Order arrival-at-venue timestamp (if the fill came from an order).
    pub arrived_at_ns: Option<i128>,
    /// Optional human-readable reason (liquidation detail).
    pub reason: Option<String>,
}

/// Why an order was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// Kill switch (`RiskLimits::trading_halted`).
    TradingHalted,
    /// Cumulative realized + unrealized PnL breached `daily_loss_limit`.
    DailyLossLimit,
    /// Strategy produced more orders in one decision than allowed.
    MaxOrdersPerDecision,
    /// Order notional exceeded `max_order_notional`.
    MaxOrderNotional,
    /// Summed decision notional exceeded `max_total_notional_per_decision`.
    MaxTotalNotional,
    /// Malformed order request (non-positive quantity/price, missing limit price ...).
    InvalidOrder,
    /// Order referenced a symbol with no registered contract spec.
    UnknownContract,
    /// Quantity rounded down to zero under the quantity step.
    QuantityRoundsToZero,
    /// Order notional fell below the symbol's `min_notional`.
    MinNotional,
    /// Reduce-only order would open or increase a position.
    ReduceOnly,
    /// Margin mode: insufficient available initial margin.
    InsufficientMargin,
    /// FOK order could not be filled in full immediately.
    FokUnfillable,
}

impl RejectReason {
    /// Stable snake_case code (matches the serialized representation).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TradingHalted => "trading_halted",
            Self::DailyLossLimit => "daily_loss_limit",
            Self::MaxOrdersPerDecision => "max_orders_per_decision",
            Self::MaxOrderNotional => "max_order_notional",
            Self::MaxTotalNotional => "max_total_notional",
            Self::InvalidOrder => "invalid_order",
            Self::UnknownContract => "unknown_contract",
            Self::QuantityRoundsToZero => "quantity_rounds_to_zero",
            Self::MinNotional => "min_notional",
            Self::ReduceOnly => "reduce_only",
            Self::InsufficientMargin => "insufficient_margin",
            Self::FokUnfillable => "fok_unfillable",
        }
    }
}

/// Why an accepted order (or its remainder) was canceled/expired without a rejection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// The order still had remaining quantity when the backtest finished.
    BacktestEnd,
    /// Resting order exceeded `order_ttl_ms`.
    TtlExpired,
    /// IOC marketable order could not fill everything and its remainder was canceled.
    IocRemainder,
    /// Book had insufficient depth to fill the remainder (IOC).
    InsufficientLiquidity,
    /// Position was liquidated in margin mode; working orders were canceled.
    Liquidated,
    /// Canceled by a [`StrategyAction::Cancel`] action.
    StrategyCancel,
}

impl CancelReason {
    /// Stable snake_case code (matches the serialized representation).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BacktestEnd => "backtest_end",
            Self::TtlExpired => "ttl_expired",
            Self::IocRemainder => "ioc_remainder",
            Self::InsufficientLiquidity => "insufficient_liquidity",
            Self::Liquidated => "liquidated",
            Self::StrategyCancel => "strategy_cancel",
        }
    }
}

/// Final audit record for one strategy order (filled, partially filled + canceled,
/// canceled/expired, or rejected). Every order produces exactly one report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderReport {
    /// Deterministic sequential order id starting at 1.
    pub order_id: u64,
    /// Client order id (`bt-<order_id>` by default).
    pub client_order_id: String,
    /// Optional cross-venue pair id.
    pub pair_id: Option<String>,
    /// Instrument.
    pub symbol: InstrumentId,
    /// Order side.
    pub side: OrderSide,
    /// Order type.
    pub order_type: OrderType,
    /// Time in force.
    pub time_in_force: TimeInForce,
    /// Reduce-only flag.
    pub reduce_only: bool,
    /// Quantity requested by the strategy.
    pub requested_quantity: Decimal,
    /// Quantity after symbol quantity-step rounding (`0` when malformed).
    pub rounded_quantity: Decimal,
    /// Rounded limit price (limit orders only).
    pub limit_price: Option<Decimal>,
    /// Rounded stop trigger price (stop orders only; omitted from JSON when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_price: Option<Decimal>,
    /// Terminal status (`Filled`, `Canceled`, `Rejected`, `Expired`).
    pub status: OrderStatus,
    /// Total filled quantity.
    pub filled_quantity: Decimal,
    /// Volume-weighted average fill price.
    pub average_fill_price: Option<Decimal>,
    /// Rejection reason when `status == Rejected`.
    pub reject_reason: Option<RejectReason>,
    /// Human-readable rejection detail (exact message for audit/diagnostics).
    pub reject_detail: Option<String>,
    /// Cancellation/expiry reason when `status` is `Canceled`/`Expired`.
    pub cancel_reason: Option<CancelReason>,
    /// Submission timestamp (canonical ns).
    pub submitted_at_ns: i128,
    /// Arrival-at-venue timestamp (canonical ns), when the order passed early
    /// validation/risk checks and was scheduled.
    pub arrived_at_ns: Option<i128>,
    /// Timestamp of the terminal state.
    pub completed_at_ns: Option<i128>,
    /// Number of fill records produced by this order.
    pub fill_count: u32,
}

/// One mark-to-market equity observation taken after each processed event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EquityPoint {
    /// Canonical event timestamp (nanoseconds).
    pub ts_ns: i128,
    /// Mark-to-market equity in quote currency.
    pub equity: Decimal,
    /// Cash/wallet balance in quote currency.
    pub cash: Decimal,
    /// Open position unrealized PnL.
    pub unrealized_pnl: Decimal,
    /// Initial margin currently used (`0` in cash accounting).
    pub margin_used: Decimal,
}

/// Side label for final position snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PositionSide {
    /// Positive quantity.
    Long,
    /// Negative quantity.
    Short,
    /// Zero quantity.
    Flat,
}

/// Final position state for one instrument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionSnapshot {
    /// Instrument.
    pub symbol: InstrumentId,
    /// Long, short or flat.
    pub side: PositionSide,
    /// Signed quantity (zero for flat).
    pub quantity: Decimal,
    /// Weighted-average entry price (`0` when flat).
    pub entry_price: Decimal,
    /// Realized PnL accumulated on this position (including funding).
    pub realized_pnl: Decimal,
    /// Unrealized PnL marked at the last known price (or entry price).
    pub unrealized_pnl: Decimal,
    /// Contract multiplier used for PnL/notional.
    pub multiplier: Decimal,
}

/// Complete deterministic output of one backtest run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacktestResult {
    /// Deterministic 128-bit FNV-1a replay hash (32 lowercase hex characters) over the
    /// canonical fills, orders, equity curve, final positions and metrics.
    pub replay_hash: String,
    /// Starting cash.
    pub initial_cash: Decimal,
    /// Final cash/wallet balance.
    pub final_cash: Decimal,
    /// Final mark-to-market equity.
    pub final_equity: Decimal,
    /// Final positions sorted by canonical symbol, including flat positions that were
    /// ever touched.
    pub final_positions: Vec<PositionSnapshot>,
    /// All simulated executions in chronological processing order.
    pub fills: Vec<Fill>,
    /// One report per strategy order in submission order.
    pub orders: Vec<OrderReport>,
    /// Equity curve (one point per processed event).
    pub equity_curve: Vec<EquityPoint>,
    /// Performance and risk metrics.
    pub metrics: BacktestMetrics,
    /// Non-fatal warnings (strategy errors, ignored malformed orders, gaps ...).
    pub warnings: Vec<String>,
    /// Number of input events processed.
    pub events_processed: u64,
    /// Number of strategy invocations.
    pub strategy_invocations: u64,
}
