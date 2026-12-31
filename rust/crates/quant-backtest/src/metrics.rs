//! Performance and risk metrics computed deterministically from backtest outputs.

use std::collections::BTreeMap;

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::math::{add, decimal_from_f64, div, mul, sub};
use quant_core::OrderStatus;

use crate::types::{EquityPoint, Fill, FillKind, OrderReport};

/// Backtest performance/risk metrics.
///
/// The first seven fields mirror Python `backtest.metrics.BacktestMetrics` exactly
/// (same formulas, same `None` semantics, same float-based Sharpe conversion); the
/// remaining fields add exact PnL/cost/activity attribution required by P6.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacktestMetrics {
    /// `(last_equity - first_equity) / first_equity * 100` (`0` with fewer than two
    /// points or a zero first equity).
    pub total_return_pct: Decimal,
    /// Largest peak-to-trough decline of the equity curve as a positive percentage.
    pub max_drawdown_pct: Decimal,
    /// Annualized (optional) Sharpe ratio of per-bar equity returns; `None` with
    /// fewer than 3 points / 2 returns or zero return variance.
    pub sharpe_ratio: Option<Decimal>,
    /// Percentage of closing fills with positive realized PnL (`None` with no closing
    /// fills).
    pub win_rate_pct: Option<Decimal>,
    /// Gross profit divided by absolute gross loss (`None` when there are no losing
    /// closing fills).
    pub profit_factor: Option<Decimal>,
    /// Number of closing fills (trade/liquidation fills releasing non-zero realized
    /// PnL) — the same `num_trades` definition as the Python baseline.
    pub num_trades: usize,
    /// Number of equity-curve observations (processed events).
    pub num_bars: usize,
    /// Initial cash configured for the run.
    pub initial_cash: Decimal,
    /// Final mark-to-market equity.
    pub final_equity: Decimal,
    /// `final_equity - initial_cash`.
    pub net_pnl: Decimal,
    /// Sum of positive closing PnL.
    pub gross_profit: Decimal,
    /// Absolute sum of negative closing PnL (positive number).
    pub gross_loss: Decimal,
    /// Sum of all fill fees (trading fees plus liquidation fees).
    pub total_fees: Decimal,
    /// Signed funding PnL (`sum(realized_pnl)` of funding settlements; negative means
    /// net funding was paid).
    pub total_funding_pnl: Decimal,
    /// Highest equity observed in the curve (`0` when empty).
    pub peak_equity: Decimal,
    /// Largest absolute peak-to-trough equity decline.
    pub max_drawdown_abs: Decimal,
    /// Total number of fill records (trade + funding + liquidation).
    pub num_fills: usize,
    /// Number of trade fills.
    pub num_trade_fills: usize,
    /// Number of funding settlements.
    pub num_funding_settlements: usize,
    /// Number of liquidation fills.
    pub num_liquidations: usize,
    /// Total strategy orders submitted.
    pub num_orders: usize,
    /// Orders finishing with status `Rejected`.
    pub num_rejected_orders: usize,
    /// Orders finishing with status `Canceled` or `Expired`.
    pub num_canceled_orders: usize,
    /// Sum of absolute quantities across trade fills.
    pub total_traded_quantity: Decimal,
    /// Sum of `quantity * price` across trade fills (quote notional before contract
    /// multiplier).
    pub total_traded_notional: Decimal,
    /// Number of orders by terminal status (stable string keys).
    pub order_status_counts: BTreeMap<String, usize>,
    /// Number of fills by kind (stable string keys: `trade`/`funding`/`liquidation`).
    pub fill_kind_counts: BTreeMap<String, usize>,
}

/// Compute all metrics from the equity curve, fills and order reports.
pub fn compute_metrics(
    equity_curve: &[EquityPoint],
    fills: &[Fill],
    orders: &[OrderReport],
    initial_cash: Decimal,
    bars_per_year: Option<Decimal>,
    risk_free_rate_per_bar: Decimal,
) -> Result<BacktestMetrics> {
    let total_return_pct = compute_total_return_pct(equity_curve)?;
    let max_drawdown_pct = compute_max_drawdown_pct(equity_curve)?;
    let sharpe_ratio = compute_sharpe_ratio(equity_curve, bars_per_year, risk_free_rate_per_bar)?;

    let mut closing_pnls = Vec::new();
    let mut total_fees = Decimal::ZERO;
    let mut total_funding_pnl = Decimal::ZERO;
    let mut trade_fills = 0_usize;
    let mut funding_settlements = 0_usize;
    let mut liquidations = 0_usize;
    let mut traded_quantity = Decimal::ZERO;
    let mut traded_notional = Decimal::ZERO;
    for fill in fills {
        total_fees = add(total_fees, fill.fee)?;
        match fill.kind {
            FillKind::Trade => {
                trade_fills += 1;
                traded_quantity = add(traded_quantity, fill.quantity)?;
                traded_notional = add(traded_notional, mul(fill.quantity, fill.price)?)?;
                if !fill.realized_pnl.is_zero() {
                    closing_pnls.push(fill.realized_pnl);
                }
            }
            FillKind::Funding => {
                funding_settlements += 1;
                total_funding_pnl = add(total_funding_pnl, fill.realized_pnl)?;
            }
            FillKind::Liquidation => {
                liquidations += 1;
                if !fill.realized_pnl.is_zero() {
                    closing_pnls.push(fill.realized_pnl);
                }
            }
        }
    }

    let win_rate_pct = compute_win_rate_pct(&closing_pnls)?;
    let (gross_profit, gross_loss) = compute_gross_profit_loss(&closing_pnls)?;
    let profit_factor = if gross_loss > Decimal::ZERO {
        Some(div(gross_profit, gross_loss)?)
    } else {
        None
    };

    let final_equity = equity_curve
        .last()
        .map_or(initial_cash, |point| point.equity);
    let net_pnl = sub(final_equity, initial_cash)?;
    let (peak_equity, max_drawdown_abs) = compute_peak_and_drawdown_abs(equity_curve)?;

    let mut order_status_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut rejected = 0_usize;
    let mut canceled = 0_usize;
    for order in orders {
        *order_status_counts
            .entry(order.status.as_str().to_owned())
            .or_default() += 1;
        match order.status {
            OrderStatus::Rejected => rejected += 1,
            OrderStatus::Canceled | OrderStatus::Expired => canceled += 1,
            _ => {}
        }
    }
    let mut fill_kind_counts: BTreeMap<String, usize> = BTreeMap::new();
    for fill in fills {
        let key = match fill.kind {
            FillKind::Trade => "trade",
            FillKind::Funding => "funding",
            FillKind::Liquidation => "liquidation",
        };
        *fill_kind_counts.entry(key.to_owned()).or_default() += 1;
    }

    Ok(BacktestMetrics {
        total_return_pct,
        max_drawdown_pct,
        sharpe_ratio,
        win_rate_pct,
        profit_factor,
        num_trades: closing_pnls.len(),
        num_bars: equity_curve.len(),
        initial_cash,
        final_equity,
        net_pnl,
        gross_profit,
        gross_loss,
        total_fees,
        total_funding_pnl,
        peak_equity,
        max_drawdown_abs,
        num_fills: fills.len(),
        num_trade_fills: trade_fills,
        num_funding_settlements: funding_settlements,
        num_liquidations: liquidations,
        num_orders: orders.len(),
        num_rejected_orders: rejected,
        num_canceled_orders: canceled,
        total_traded_quantity: traded_quantity,
        total_traded_notional: traded_notional,
        order_status_counts,
        fill_kind_counts,
    })
}

fn compute_total_return_pct(equity_curve: &[EquityPoint]) -> Result<Decimal> {
    if equity_curve.len() < 2 {
        return Ok(Decimal::ZERO);
    }
    let start = equity_curve[0].equity;
    let end = equity_curve[equity_curve.len() - 1].equity;
    if start.is_zero() {
        return Ok(Decimal::ZERO);
    }
    let hundred = Decimal::new(100, 0);
    mul(div(sub(end, start)?, start)?, hundred)
}

fn compute_max_drawdown_pct(equity_curve: &[EquityPoint]) -> Result<Decimal> {
    let mut peak: Option<Decimal> = None;
    let mut max_drawdown = Decimal::ZERO;
    for point in equity_curve {
        if peak.is_none_or(|current| point.equity > current) {
            peak = Some(point.equity);
        }
        if let Some(current_peak) = peak {
            if current_peak > Decimal::ZERO {
                let drawdown = div(sub(current_peak, point.equity)?, current_peak)?;
                if drawdown > max_drawdown {
                    max_drawdown = drawdown;
                }
            }
        }
    }
    mul(max_drawdown, Decimal::new(100, 0))
}

fn compute_peak_and_drawdown_abs(equity_curve: &[EquityPoint]) -> Result<(Decimal, Decimal)> {
    let mut peak: Option<Decimal> = None;
    let mut max_drawdown = Decimal::ZERO;
    let mut peak_equity = Decimal::ZERO;
    for point in equity_curve {
        if peak.is_none_or(|current| point.equity > current) {
            peak = Some(point.equity);
        }
        if let Some(current_peak) = peak {
            if current_peak > peak_equity {
                peak_equity = current_peak;
            }
            let drawdown = sub(current_peak, point.equity)?;
            if drawdown > max_drawdown {
                max_drawdown = drawdown;
            }
        }
    }
    Ok((peak_equity, max_drawdown))
}

fn compute_sharpe_ratio(
    equity_curve: &[EquityPoint],
    bars_per_year: Option<Decimal>,
    risk_free_rate_per_bar: Decimal,
) -> Result<Option<Decimal>> {
    if equity_curve.len() < 3 {
        return Ok(None);
    }
    let rf = risk_free_rate_per_bar.to_f64().ok_or_else(|| {
        crate::error::BacktestError::Arithmetic("risk_free_rate_per_bar out of f64 range".into())
    })?;
    let mut returns: Vec<f64> = Vec::with_capacity(equity_curve.len() - 1);
    for window in equity_curve.windows(2) {
        let prev = window[0].equity.to_f64().ok_or_else(|| {
            crate::error::BacktestError::Arithmetic("equity out of f64 range".into())
        })?;
        let cur = window[1].equity.to_f64().ok_or_else(|| {
            crate::error::BacktestError::Arithmetic("equity out of f64 range".into())
        })?;
        if prev == 0.0 {
            continue;
        }
        returns.push((cur - prev) / prev - rf);
    }
    if returns.len() < 2 {
        return Ok(None);
    }
    let count = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / count;
    let variance = returns
        .iter()
        .map(|value| (value - mean) * (value - mean))
        .sum::<f64>()
        / (count - 1.0);
    let std = variance.sqrt();
    if std == 0.0 {
        return Ok(None);
    }
    let per_bar = mean / std;
    let sharpe = match bars_per_year {
        Some(bars) => {
            let factor = bars.to_f64().ok_or_else(|| {
                crate::error::BacktestError::Arithmetic("bars_per_year out of f64 range".into())
            })?;
            per_bar * factor.sqrt()
        }
        None => per_bar,
    };
    Ok(Some(decimal_from_f64(sharpe)?))
}

fn compute_win_rate_pct(closing_pnls: &[Decimal]) -> Result<Option<Decimal>> {
    if closing_pnls.is_empty() {
        return Ok(None);
    }
    let wins = closing_pnls
        .iter()
        .filter(|pnl| pnl.is_sign_positive() && !pnl.is_zero())
        .count();
    let rate = div(
        Decimal::from(wins as u64),
        Decimal::from(closing_pnls.len() as u64),
    )?;
    Ok(Some(mul(rate, Decimal::new(100, 0))?))
}

fn compute_gross_profit_loss(closing_pnls: &[Decimal]) -> Result<(Decimal, Decimal)> {
    let mut gross_profit = Decimal::ZERO;
    let mut gross_loss = Decimal::ZERO;
    for pnl in closing_pnls {
        if *pnl > Decimal::ZERO {
            gross_profit = add(gross_profit, *pnl)?;
        } else if *pnl < Decimal::ZERO {
            gross_loss = add(gross_loss, *pnl)?;
        }
    }
    if gross_loss.is_sign_negative() {
        gross_loss = Decimal::ZERO.checked_sub(gross_loss).ok_or_else(|| {
            crate::error::BacktestError::Arithmetic("gross loss negation overflow".into())
        })?;
    }
    Ok((gross_profit, gross_loss))
}
