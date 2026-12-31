//! Deterministic 128-bit FNV-1a replay hash over backtest outputs.
//!
//! The hash is computed over a typed, length-prefixed canonical encoding of the
//! deterministic parts of [`crate::BacktestResult`] (fills, orders, equity curve,
//! final positions, metrics, warnings and counters). It deliberately avoids
//! `HashMap` iteration order, pointer addresses, wall-clock time and floating-point
//! formatting ambiguity: decimals are hashed through a normalized exact string.

use rust_decimal::Decimal;

use crate::metrics::BacktestMetrics;
use crate::types::{BacktestResult, EquityPoint, Fill, OrderReport, PositionSnapshot};

const FNV_OFFSET_BASIS_128: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV_PRIME_128: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

struct Hasher128 {
    state: u128,
}

impl Hasher128 {
    fn new() -> Self {
        Self {
            state: FNV_OFFSET_BASIS_128,
        }
    }

    fn bytes(&mut self, data: &[u8]) {
        for byte in data {
            self.state ^= u128::from(*byte);
            self.state = self.state.wrapping_mul(FNV_PRIME_128);
        }
    }

    fn u8(&mut self, value: u8) {
        self.bytes(&[value]);
    }

    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn u32(&mut self, value: u32) {
        self.bytes(&value.to_be_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_be_bytes());
    }

    fn i128(&mut self, value: i128) {
        self.bytes(&value.to_be_bytes());
    }

    fn str(&mut self, value: &str) {
        self.u64(value.len() as u64);
        self.bytes(value.as_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            Some(text) => {
                self.u8(1);
                self.str(text);
            }
            None => self.u8(0),
        }
    }

    fn decimal(&mut self, value: Decimal) {
        // Normalize trims trailing zeros so `100.00` and `100` hash identically,
        // matching the equality semantics of `Decimal` (1.00 == 1).
        let normalized = value.normalize();
        self.str(&normalized.to_string());
    }

    fn opt_decimal(&mut self, value: Option<Decimal>) {
        match value {
            Some(inner) => {
                self.u8(1);
                self.decimal(inner);
            }
            None => self.u8(0),
        }
    }

    fn opt_i128(&mut self, value: Option<i128>) {
        match value {
            Some(inner) => {
                self.u8(1);
                self.i128(inner);
            }
            None => self.u8(0),
        }
    }

    fn opt_u64(&mut self, value: Option<u64>) {
        match value {
            Some(inner) => {
                self.u8(1);
                self.u64(inner);
            }
            None => self.u8(0),
        }
    }

    fn finish_hex(self) -> String {
        format!("{:032x}", self.state)
    }
}

/// Compute the deterministic replay hash for a result.
///
/// `result.replay_hash` itself is ignored; everything else is included in a fixed
/// order. Equal deterministic outputs always produce the same 32-hex-character hash.
#[must_use]
pub fn compute_replay_hash(result: &BacktestResult) -> String {
    let mut hasher = Hasher128::new();
    hasher.str("quant-backtest-v1");
    hasher.decimal(result.initial_cash);
    hasher.decimal(result.final_cash);
    hasher.decimal(result.final_equity);
    hasher.u64(result.events_processed);
    hasher.u64(result.strategy_invocations);

    hasher.u64(result.fills.len() as u64);
    for fill in &result.fills {
        hash_fill(&mut hasher, fill);
    }

    hasher.u64(result.orders.len() as u64);
    for order in &result.orders {
        hash_order(&mut hasher, order);
    }

    hasher.u64(result.final_positions.len() as u64);
    for position in &result.final_positions {
        hash_position(&mut hasher, position);
    }

    hasher.u64(result.equity_curve.len() as u64);
    for point in &result.equity_curve {
        hash_equity_point(&mut hasher, point);
    }

    hash_metrics(&mut hasher, &result.metrics);

    hasher.u64(result.warnings.len() as u64);
    for warning in &result.warnings {
        hasher.str(warning);
    }

    hasher.finish_hex()
}

fn hash_fill(hasher: &mut Hasher128, fill: &Fill) {
    hasher.u64(fill.fill_id);
    hasher.str(match fill.kind {
        crate::types::FillKind::Trade => "trade",
        crate::types::FillKind::Funding => "funding",
        crate::types::FillKind::Liquidation => "liquidation",
    });
    hasher.opt_u64(fill.order_id);
    hasher.opt_str(fill.pair_id.as_deref());
    hasher.str(&fill.symbol.canonical());
    hasher.i128(fill.ts_ns);
    hasher.opt_str(fill.side.map(side_str));
    hasher.decimal(fill.quantity);
    hasher.decimal(fill.price);
    hasher.decimal(fill.fee);
    hasher.decimal(fill.realized_pnl);
    hasher.bool(fill.is_maker);
    hasher.opt_i128(fill.submitted_at_ns);
    hasher.opt_i128(fill.arrived_at_ns);
    hasher.opt_str(fill.reason.as_deref());
}

fn hash_order(hasher: &mut Hasher128, order: &OrderReport) {
    hasher.u64(order.order_id);
    hasher.str(&order.client_order_id);
    hasher.opt_str(order.pair_id.as_deref());
    hasher.str(&order.symbol.canonical());
    hasher.str(side_str(order.side));
    hasher.str(match order.order_type {
        quant_core::OrderType::Market => "MARKET",
        quant_core::OrderType::Limit => "LIMIT",
    });
    hasher.str(match order.time_in_force {
        quant_core::TimeInForce::Gtc => "GTC",
        quant_core::TimeInForce::Ioc => "IOC",
        quant_core::TimeInForce::Fok => "FOK",
    });
    hasher.bool(order.reduce_only);
    hasher.decimal(order.requested_quantity);
    hasher.decimal(order.rounded_quantity);
    hasher.opt_decimal(order.limit_price);
    hasher.str(order.status.as_str());
    hasher.decimal(order.filled_quantity);
    hasher.opt_decimal(order.average_fill_price);
    hasher.opt_str(order.reject_reason.map(|reason| reason.as_str()));
    hasher.opt_str(order.reject_detail.as_deref());
    hasher.opt_str(order.cancel_reason.map(|reason| reason.as_str()));
    hasher.i128(order.submitted_at_ns);
    hasher.opt_i128(order.arrived_at_ns);
    hasher.opt_i128(order.completed_at_ns);
    hasher.u32(order.fill_count);
}

fn hash_position(hasher: &mut Hasher128, position: &PositionSnapshot) {
    hasher.str(&position.symbol.canonical());
    hasher.str(match position.side {
        crate::types::PositionSide::Long => "LONG",
        crate::types::PositionSide::Short => "SHORT",
        crate::types::PositionSide::Flat => "FLAT",
    });
    hasher.decimal(position.quantity);
    hasher.decimal(position.entry_price);
    hasher.decimal(position.realized_pnl);
    hasher.decimal(position.unrealized_pnl);
    hasher.decimal(position.multiplier);
}

fn hash_equity_point(hasher: &mut Hasher128, point: &EquityPoint) {
    hasher.i128(point.ts_ns);
    hasher.decimal(point.equity);
    hasher.decimal(point.cash);
    hasher.decimal(point.unrealized_pnl);
    hasher.decimal(point.margin_used);
}

fn hash_metrics(hasher: &mut Hasher128, metrics: &BacktestMetrics) {
    hasher.decimal(metrics.total_return_pct);
    hasher.decimal(metrics.max_drawdown_pct);
    hasher.opt_decimal(metrics.sharpe_ratio);
    hasher.opt_decimal(metrics.win_rate_pct);
    hasher.opt_decimal(metrics.profit_factor);
    hasher.u64(metrics.num_trades as u64);
    hasher.u64(metrics.num_bars as u64);
    hasher.decimal(metrics.initial_cash);
    hasher.decimal(metrics.final_equity);
    hasher.decimal(metrics.net_pnl);
    hasher.decimal(metrics.gross_profit);
    hasher.decimal(metrics.gross_loss);
    hasher.decimal(metrics.total_fees);
    hasher.decimal(metrics.total_funding_pnl);
    hasher.decimal(metrics.peak_equity);
    hasher.decimal(metrics.max_drawdown_abs);
    hasher.u64(metrics.num_fills as u64);
    hasher.u64(metrics.num_trade_fills as u64);
    hasher.u64(metrics.num_funding_settlements as u64);
    hasher.u64(metrics.num_liquidations as u64);
    hasher.u64(metrics.num_orders as u64);
    hasher.u64(metrics.num_rejected_orders as u64);
    hasher.u64(metrics.num_canceled_orders as u64);
    hasher.decimal(metrics.total_traded_quantity);
    hasher.decimal(metrics.total_traded_notional);
    hasher.u64(metrics.order_status_counts.len() as u64);
    for (key, value) in &metrics.order_status_counts {
        hasher.str(key);
        hasher.u64(*value as u64);
    }
    hasher.u64(metrics.fill_kind_counts.len() as u64);
    for (key, value) in &metrics.fill_kind_counts {
        hasher.str(key);
        hasher.u64(*value as u64);
    }
}

fn side_str(side: quant_core::OrderSide) -> &'static str {
    match side {
        quant_core::OrderSide::Buy => "BUY",
        quant_core::OrderSide::Sell => "SELL",
    }
}
