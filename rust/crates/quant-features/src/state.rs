//! Per-symbol incremental state and bar accumulators.

use std::collections::{BTreeMap, VecDeque};

use rust_decimal::Decimal;

use quant_core::{InstrumentId, Price, Quantity};
use quant_events::{OrderBookDelta, OrderBookLevel, OrderBookSnapshot, TickSide, TradeTick};
use quant_orderbook::{ApplyOutcome, L2OrderBook, SequencePolicy};

use crate::error::{FeatureError, Result};
use crate::interval::FeatureInterval;
use crate::math::{add, checked_ln, checked_sqrt, div, mul, neg, ratio, sub};
use crate::values::FeatureValues;

/// Cached best-first top-N levels of the book.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LevelSnapshot {
    pub bids: Vec<OrderBookLevel>,
    pub asks: Vec<OrderBookLevel>,
}

impl LevelSnapshot {
    pub(crate) fn from_book(book: &L2OrderBook, depth: usize) -> Self {
        Self {
            bids: book.top_bids(depth),
            asks: book.top_asks(depth),
        }
    }

    fn best_bid(&self) -> Option<&OrderBookLevel> {
        self.bids.first()
    }

    fn best_ask(&self) -> Option<&OrderBookLevel> {
        self.asks.first()
    }
}

/// Accumulators for the currently open bar of one symbol.
#[derive(Clone, Debug)]
pub(crate) struct BarAccumulator {
    pub window_open_ns: i128,
    pub window_close_ns: i128,
    pub ofi: Decimal,
    pub multi_level_ofi: Decimal,
    pub peak_depth: Option<Decimal>,
    pub max_withdrawal: Decimal,
    pub cvd_delta: Decimal,
    pub buy_volume: Decimal,
    pub sell_volume: Decimal,
    pub volume: Decimal,
    pub trade_count: u64,
    pub trade_last_price: Option<Decimal>,
    pub sum_sq_log_returns: Decimal,
    pub slope_n: u64,
    pub slope_sx: Decimal,
    pub slope_sy: Decimal,
    pub slope_sxy: Decimal,
    pub slope_sxx: Decimal,
    pub oi_open: Option<Decimal>,
}

impl BarAccumulator {
    fn new(
        window_open_ns: i128,
        window_close_ns: i128,
        peak_depth: Option<Decimal>,
        oi_open: Option<Decimal>,
    ) -> Self {
        Self {
            window_open_ns,
            window_close_ns,
            ofi: Decimal::ZERO,
            multi_level_ofi: Decimal::ZERO,
            peak_depth,
            max_withdrawal: Decimal::ZERO,
            cvd_delta: Decimal::ZERO,
            buy_volume: Decimal::ZERO,
            sell_volume: Decimal::ZERO,
            volume: Decimal::ZERO,
            trade_count: 0,
            trade_last_price: None,
            sum_sq_log_returns: Decimal::ZERO,
            slope_n: 0,
            slope_sx: Decimal::ZERO,
            slope_sy: Decimal::ZERO,
            slope_sxy: Decimal::ZERO,
            slope_sxx: Decimal::ZERO,
            oi_open,
        }
    }
}

/// Incremental state for one instrument, independent of the aggregation interval
/// except for the currently open bar.
#[derive(Clone, Debug)]
pub(crate) struct SymbolState {
    pub symbol: InstrumentId,
    pub policy: SequencePolicy,
    pub book: L2OrderBook,
    pub prev_levels: Option<LevelSnapshot>,
    pub book_usable: bool,
    pub last_obi: Decimal,
    pub last_depth_imbalance: Decimal,
    pub last_microprice: Decimal,
    pub last_spread: Decimal,
    pub last_mid: Decimal,
    pub last_trade_price: Decimal,
    pub last_depth_total: Decimal,
    pub cvd_session: Decimal,
    pub funding_history: VecDeque<Decimal>,
    pub funding_zscore: Decimal,
    pub last_oi: Option<Decimal>,
    pub open_bar: Option<BarAccumulator>,
    /// Bar-close mark prices keyed by `window_open_ns` for cross-venue returns.
    pub bar_closes: BTreeMap<i128, Decimal>,
}

impl SymbolState {
    pub(crate) fn new(symbol: InstrumentId, policy: SequencePolicy) -> Self {
        let book = L2OrderBook::with_policy(symbol.clone(), policy);
        Self {
            symbol,
            policy,
            book,
            prev_levels: None,
            book_usable: false,
            last_obi: Decimal::ZERO,
            last_depth_imbalance: Decimal::ZERO,
            last_microprice: Decimal::ZERO,
            last_spread: Decimal::ZERO,
            last_mid: Decimal::ZERO,
            last_trade_price: Decimal::ZERO,
            last_depth_total: Decimal::ZERO,
            cvd_session: Decimal::ZERO,
            funding_history: VecDeque::new(),
            funding_zscore: Decimal::ZERO,
            last_oi: None,
            open_bar: None,
            bar_closes: BTreeMap::new(),
        }
    }

    /// Ensure an open bar covers `ts_ns`.
    pub(crate) fn ensure_bar(&mut self, ts_ns: i128, interval: FeatureInterval) -> Result<()> {
        if self.open_bar.is_some() {
            return Ok(());
        }
        let window_open_ns = interval.bucket_open_ns(ts_ns);
        let window_close_ns = window_open_ns
            .checked_add(interval.duration_ns())
            .ok_or_else(|| FeatureError::Arithmetic("bar close timestamp overflow".into()))?;
        let peak_depth = if self.book_usable {
            Some(self.last_depth_total)
        } else {
            None
        };
        self.open_bar = Some(BarAccumulator::new(
            window_open_ns,
            window_close_ns,
            peak_depth,
            self.last_oi,
        ));
        Ok(())
    }

    /// Take the open bar for finalization.
    pub(crate) fn take_bar(&mut self) -> Option<BarAccumulator> {
        self.open_bar.take()
    }

    /// Invalidate all order-book state (after a gap / sequence break); the next
    /// usable book state requires a fresh snapshot.
    pub(crate) fn reset_book(&mut self) {
        self.book = L2OrderBook::with_policy(self.symbol.clone(), self.policy);
        self.prev_levels = None;
        self.book_usable = false;
        self.last_obi = Decimal::ZERO;
        self.last_depth_imbalance = Decimal::ZERO;
        self.last_microprice = Decimal::ZERO;
        self.last_spread = Decimal::ZERO;
        self.last_mid = Decimal::ZERO;
        self.last_depth_total = Decimal::ZERO;
        if let Some(bar) = &mut self.open_bar {
            bar.peak_depth = None;
        }
    }

    pub(crate) fn on_snapshot(&mut self, snapshot: &OrderBookSnapshot, depth: usize) -> Result<()> {
        self.book.apply_snapshot(snapshot)?;
        let levels = LevelSnapshot::from_book(&self.book, depth);
        let usable = self.book.is_usable();
        self.update_book_metrics(&levels, true)?;
        self.prev_levels = if usable { Some(levels) } else { None };
        Ok(())
    }

    pub(crate) fn on_delta(&mut self, delta: &OrderBookDelta, depth: usize) -> Result<()> {
        match self.book.apply_delta(delta)? {
            ApplyOutcome::Applied => {
                let levels = LevelSnapshot::from_book(&self.book, depth);
                let (ofi, multi_level_ofi) = match self.prev_levels.as_ref() {
                    Some(prev) => (
                        best_level_ofi(prev, &levels)?,
                        multi_level_ofi(prev, &levels, depth)?,
                    ),
                    None => (Decimal::ZERO, Decimal::ZERO),
                };
                if let Some(bar) = self.open_bar.as_mut() {
                    bar.ofi = add(bar.ofi, ofi)?;
                    bar.multi_level_ofi = add(bar.multi_level_ofi, multi_level_ofi)?;
                }
                self.update_book_metrics(&levels, false)?;
                self.prev_levels = Some(levels);
            }
            ApplyOutcome::DuplicateOrStale | ApplyOutcome::RequiresSnapshot => {}
            ApplyOutcome::Gap(_) => {
                tracing::warn!(
                    symbol = %self.symbol.canonical(),
                    "order book sequence gap in feature engine; suspending book-derived features until snapshot"
                );
                self.reset_book();
            }
        }
        Ok(())
    }

    /// Recompute book-derived state after a snapshot or accepted delta.
    fn update_book_metrics(&mut self, levels: &LevelSnapshot, reset_peak: bool) -> Result<()> {
        if !self.book.is_usable() {
            self.book_usable = false;
            self.last_obi = Decimal::ZERO;
            self.last_depth_imbalance = Decimal::ZERO;
            self.last_microprice = Decimal::ZERO;
            self.last_spread = Decimal::ZERO;
            self.last_mid = Decimal::ZERO;
            self.last_depth_total = Decimal::ZERO;
            if let Some(bar) = &mut self.open_bar {
                bar.peak_depth = None;
            }
            return Ok(());
        }

        let (bid_price, bid_qty) = self
            .book
            .best_bid()
            .ok_or_else(|| FeatureError::Arithmetic("usable book missing best bid".into()))?;
        let (ask_price, ask_qty) = self
            .book
            .best_ask()
            .ok_or_else(|| FeatureError::Arithmetic("usable book missing best ask".into()))?;
        let bid_p = price_value(bid_price);
        let ask_p = price_value(ask_price);
        let bid_q = quantity_value(bid_qty);
        let ask_q = quantity_value(ask_qty);
        let best_sum = add(bid_q, ask_q)?;
        let obi = ratio(sub(bid_q, ask_q)?, best_sum)?;
        let microprice = if best_sum.is_zero() {
            Decimal::ZERO
        } else {
            let weighted = add(mul(ask_p, bid_q)?, mul(bid_p, ask_q)?)?;
            div(weighted, best_sum)?
        };
        let spread = sub(ask_p, bid_p)?;
        let mid = div(add(bid_p, ask_p)?, Decimal::from(2))?;
        let bid_depth = sum_quantities(&levels.bids)?;
        let ask_depth = sum_quantities(&levels.asks)?;
        let depth_total = add(bid_depth, ask_depth)?;
        let depth_imbalance = ratio(sub(bid_depth, ask_depth)?, depth_total)?;

        self.book_usable = true;
        self.last_obi = obi;
        self.last_depth_imbalance = depth_imbalance;
        self.last_microprice = microprice;
        self.last_spread = spread;
        self.last_mid = mid;
        self.last_depth_total = depth_total;

        if let Some(bar) = &mut self.open_bar {
            if reset_peak {
                bar.peak_depth = Some(depth_total);
            } else {
                match bar.peak_depth {
                    Some(peak) => {
                        if depth_total > peak {
                            bar.peak_depth = Some(depth_total);
                        } else if peak > Decimal::ZERO {
                            let drawdown = div(sub(peak, depth_total)?, peak)?;
                            if drawdown > bar.max_withdrawal {
                                bar.max_withdrawal = drawdown;
                            }
                        }
                    }
                    None => bar.peak_depth = Some(depth_total),
                }
            }
        }
        Ok(())
    }

    pub(crate) fn on_trade(&mut self, trade: &TradeTick, ts_ns: i128) -> Result<()> {
        let price = price_value(trade.price);
        let quantity = quantity_value(trade.quantity);
        let bar = self.open_bar.as_mut().ok_or_else(|| {
            FeatureError::InvalidConfig("trade processed without an open bar".into())
        })?;

        bar.trade_count = bar.trade_count.saturating_add(1);
        bar.volume = add(bar.volume, quantity)?;
        let signed = match trade.side {
            TickSide::Buy => {
                bar.buy_volume = add(bar.buy_volume, quantity)?;
                quantity
            }
            TickSide::Sell => {
                bar.sell_volume = add(bar.sell_volume, quantity)?;
                neg(quantity)?
            }
        };
        bar.cvd_delta = add(bar.cvd_delta, signed)?;
        self.cvd_session = add(self.cvd_session, signed)?;

        if let Some(previous_price) = bar.trade_last_price {
            if price > Decimal::ZERO && previous_price > Decimal::ZERO {
                let price_ratio = div(price, previous_price)?;
                let log_return = checked_ln(price_ratio)?;
                let squared = mul(log_return, log_return)?;
                bar.sum_sq_log_returns = add(bar.sum_sq_log_returns, squared)?;
            }
        }
        bar.trade_last_price = Some(price);
        self.last_trade_price = price;

        // Slope sufficient statistics: x = milliseconds since bar open, y = trade price.
        let offset_ms = (ts_ns - bar.window_open_ns) / 1_000_000;
        let x = Decimal::from(
            i64::try_from(offset_ms)
                .map_err(|_| FeatureError::Arithmetic("bar offset out of range".into()))?,
        );
        bar.slope_n = bar.slope_n.saturating_add(1);
        bar.slope_sx = add(bar.slope_sx, x)?;
        bar.slope_sy = add(bar.slope_sy, price)?;
        bar.slope_sxy = add(bar.slope_sxy, mul(x, price)?)?;
        bar.slope_sxx = add(bar.slope_sxx, mul(x, x)?)?;
        Ok(())
    }

    pub(crate) fn on_funding(&mut self, funding_rate: Decimal, window: usize) -> Result<()> {
        self.funding_history.push_back(funding_rate);
        while self.funding_history.len() > window {
            self.funding_history.pop_front();
        }
        let count = self.funding_history.len();
        if count < 3 {
            self.funding_zscore = Decimal::ZERO;
            return Ok(());
        }
        let zscore = {
            let n = Decimal::from(count as u64);
            let mut sum = Decimal::ZERO;
            for rate in &self.funding_history {
                sum = add(sum, *rate)?;
            }
            let mean = div(sum, n)?;
            let mut sq = Decimal::ZERO;
            for rate in &self.funding_history {
                let diff = sub(*rate, mean)?;
                sq = add(sq, mul(diff, diff)?)?;
            }
            let variance = div(sq, n)?;
            let std_dev = checked_sqrt(variance)?;
            if std_dev.is_zero() {
                Decimal::ZERO
            } else {
                div(sub(funding_rate, mean)?, std_dev)?
            }
        };
        self.funding_zscore = zscore;
        Ok(())
    }

    pub(crate) fn on_open_interest(&mut self, open_interest: Decimal) -> Result<()> {
        let prior = self.last_oi;
        if let Some(bar) = self.open_bar.as_mut() {
            if bar.oi_open.is_none() {
                bar.oi_open = Some(prior.unwrap_or(open_interest));
            }
        }
        self.last_oi = Some(open_interest);
        Ok(())
    }

    /// Build the exact feature values for a finalized bar from bar accumulators
    /// and carried book/funding/OI state.
    pub(crate) fn build_values(&self, bar: &BarAccumulator) -> Result<FeatureValues> {
        let trade_total = add(bar.buy_volume, bar.sell_volume)?;
        let trade_imbalance = ratio(sub(bar.buy_volume, bar.sell_volume)?, trade_total)?;
        let realized_vol = if bar.sum_sq_log_returns.is_zero() {
            Decimal::ZERO
        } else {
            checked_sqrt(bar.sum_sq_log_returns)?
        };
        let slope = if bar.slope_n < 2 {
            Decimal::ZERO
        } else {
            let n = Decimal::from(bar.slope_n);
            let numerator = sub(mul(n, bar.slope_sxy)?, mul(bar.slope_sx, bar.slope_sy)?)?;
            let denominator = sub(mul(n, bar.slope_sxx)?, mul(bar.slope_sx, bar.slope_sx)?)?;
            if denominator.is_zero() {
                Decimal::ZERO
            } else {
                div(numerator, denominator)?
            }
        };
        let (oi_delta, oi_delta_pct) = match (bar.oi_open, self.last_oi) {
            (Some(open), Some(last)) => {
                let delta = sub(last, open)?;
                let pct = if open.is_zero() {
                    Decimal::ZERO
                } else {
                    div(delta, open)?
                };
                (delta, pct)
            }
            _ => (Decimal::ZERO, Decimal::ZERO),
        };

        Ok(FeatureValues {
            ofi: bar.ofi,
            multi_level_ofi: bar.multi_level_ofi,
            obi: self.last_obi,
            depth_imbalance: self.last_depth_imbalance,
            microprice: self.last_microprice,
            spread: self.last_spread,
            cvd: self.cvd_session,
            cvd_delta: bar.cvd_delta,
            trade_imbalance,
            realized_vol,
            slope,
            liquidity_withdrawal: bar.max_withdrawal,
            cross_venue_lead_lag: Decimal::ZERO,
            funding_zscore: self.funding_zscore,
            oi_delta,
            oi_delta_pct,
            mid_price: self.last_mid,
            last_trade_price: self.last_trade_price,
            trade_count: bar.trade_count,
            volume: bar.volume,
            book_usable: self.book_usable,
        })
    }
}

fn price_value(price: Price) -> Decimal {
    price.value()
}

fn quantity_value(quantity: Quantity) -> Decimal {
    quantity.value()
}

fn sum_quantities(levels: &[OrderBookLevel]) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for level in levels {
        total = add(total, level.quantity.value())?;
    }
    Ok(total)
}

fn side_level_ofi(
    previous: Option<&OrderBookLevel>,
    current: Option<&OrderBookLevel>,
    is_bid: bool,
) -> Result<Decimal> {
    match (previous, current) {
        (None, None) => Ok(Decimal::ZERO),
        (None, Some(new_level)) => {
            let qty = new_level.quantity.value();
            if is_bid {
                Ok(qty)
            } else {
                neg(qty)
            }
        }
        (Some(old_level), None) => {
            let qty = old_level.quantity.value();
            if is_bid {
                neg(qty)
            } else {
                Ok(qty)
            }
        }
        (Some(old_level), Some(new_level)) => {
            let old_price = old_level.price.value();
            let new_price = new_level.price.value();
            let old_qty = old_level.quantity.value();
            let new_qty = new_level.quantity.value();
            if is_bid {
                if new_price > old_price {
                    Ok(new_qty)
                } else if new_price == old_price {
                    sub(new_qty, old_qty)
                } else {
                    neg(old_qty)
                }
            } else if new_price < old_price {
                neg(new_qty)
            } else if new_price == old_price {
                sub(old_qty, new_qty)
            } else {
                Ok(old_qty)
            }
        }
    }
}

/// Cont-Kukanov-Stoikov top-of-book OFI contribution between two book states.
fn best_level_ofi(previous: &LevelSnapshot, current: &LevelSnapshot) -> Result<Decimal> {
    let (Some(prev_bid), Some(prev_ask), Some(new_bid), Some(new_ask)) = (
        previous.best_bid(),
        previous.best_ask(),
        current.best_bid(),
        current.best_ask(),
    ) else {
        return Ok(Decimal::ZERO);
    };

    let prev_bid_price = prev_bid.price.value();
    let new_bid_price = new_bid.price.value();
    let prev_bid_qty = prev_bid.quantity.value();
    let new_bid_qty = new_bid.quantity.value();
    let bid = if new_bid_price > prev_bid_price {
        new_bid_qty
    } else if new_bid_price == prev_bid_price {
        sub(new_bid_qty, prev_bid_qty)?
    } else {
        neg(prev_bid_qty)?
    };

    let prev_ask_price = prev_ask.price.value();
    let new_ask_price = new_ask.price.value();
    let prev_ask_qty = prev_ask.quantity.value();
    let new_ask_qty = new_ask.quantity.value();
    let ask = if new_ask_price < prev_ask_price {
        neg(new_ask_qty)?
    } else if new_ask_price == prev_ask_price {
        sub(prev_ask_qty, new_ask_qty)?
    } else {
        prev_ask_qty
    };

    add(bid, ask)
}

/// Multi-level OFI summed over the top `depth` aligned levels on both sides.
fn multi_level_ofi(
    previous: &LevelSnapshot,
    current: &LevelSnapshot,
    depth: usize,
) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for index in 0..depth {
        let bid = side_level_ofi(previous.bids.get(index), current.bids.get(index), true)?;
        let ask = side_level_ofi(previous.asks.get(index), current.asks.get(index), false)?;
        total = add(total, add(bid, ask)?)?;
    }
    Ok(total)
}
