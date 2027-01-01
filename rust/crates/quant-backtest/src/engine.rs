//! Deterministic event-driven backtest engine.
//!
//! The engine replays [`quant_events::EventEnvelope`] streams through a
//! [`crate::Strategy`] using an explicit canonical clock, per-symbol market state,
//! an L2 order book, order latency, resting-limit queues, partial fills, fee/slippage
//! models, perpetual funding settlement and (optionally) a margin ledger with
//! forced liquidation.
//!
//! All account and PnL arithmetic is exact decimal. All iteration orders are
//! deterministic (`BTreeMap`/`BTreeSet`/submission order), so replaying the same
//! events against the same configuration produces an identical
//! [`crate::BacktestResult::replay_hash`].

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use tracing::{debug, info};

use quant_core::{
    ContractSpec, InstrumentId, OrderSide, OrderStatus, OrderType, Price, QuantError, Quantity,
    TimeInForce, NS_PER_MS,
};
use quant_events::{Candle, EventEnvelope, MarketEvent, TradeTick};
use quant_orderbook::{ApplyOutcome, L2OrderBook};

use crate::config::{AccountingMode, BacktestConfig};
use crate::error::{BacktestError, Result};
use crate::hash::compute_replay_hash;
use crate::math::{abs, add, bps_of, div, mul, neg, sub};
use crate::metrics::compute_metrics;
use crate::strategy::{
    BookView, MarketEventKind, MarketView, PortfolioView, PositionView, Strategy,
};
use crate::types::{
    BacktestResult, CancelReason, EquityPoint, Fill, FillKind, OrderReport, OrderRequest,
    PositionSide, PositionSnapshot, RejectReason, StrategyAction,
};

/// Number of book levels exposed to strategies and used for book-walk pricing.
const BOOK_VIEW_LEVELS: usize = 25;

/// Hard cap on funding boundaries settled in one step (guards runaway time jumps).
const MAX_FUNDING_BOUNDARIES_PER_STEP: usize = 100_000;

/// Best-first `(price, quantity)` levels for the bid and ask sides of a usable book.
type BookLevels = (Vec<(Decimal, Decimal)>, Vec<(Decimal, Decimal)>);

#[derive(Clone, Debug)]
struct PositionState {
    quantity: Decimal,
    entry_price: Decimal,
    realized_pnl: Decimal,
    multiplier: Decimal,
}

impl PositionState {
    fn new(multiplier: Decimal) -> Self {
        Self {
            quantity: Decimal::ZERO,
            entry_price: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
            multiplier,
        }
    }
}

#[derive(Clone, Debug)]
struct SymbolMarket {
    symbol: InstrumentId,
    last_price: Option<Decimal>,
    last_candle: Option<Candle>,
    last_trade: Option<TradeTick>,
    last_funding_rate: Option<Decimal>,
    book: Option<L2OrderBook>,
    book_view: Option<BookView>,
    funding_history: Vec<(i128, Decimal)>,
    last_funding_ts_ms: Option<i128>,
}

impl SymbolMarket {
    fn new(symbol: InstrumentId) -> Self {
        Self {
            symbol,
            last_price: None,
            last_candle: None,
            last_trade: None,
            last_funding_rate: None,
            book: None,
            book_view: None,
            funding_history: Vec::new(),
            last_funding_ts_ms: None,
        }
    }

    fn refresh_book_view(&mut self) {
        if let Some(book) = &self.book {
            let usable = book.is_usable();
            let bids = book
                .top_bids(BOOK_VIEW_LEVELS)
                .into_iter()
                .map(|level| (level.price.value(), level.quantity.value()))
                .collect();
            let asks = book
                .top_asks(BOOK_VIEW_LEVELS)
                .into_iter()
                .map(|level| (level.price.value(), level.quantity.value()))
                .collect();
            self.book_view = Some(BookView { usable, bids, asks });
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PlannedSlice {
    quantity: Decimal,
    price: Decimal,
    is_maker: bool,
}

#[derive(Clone, Debug)]
struct WorkingOrder {
    order_id: u64,
    symbol: InstrumentId,
    side: OrderSide,
    order_type: OrderType,
    time_in_force: TimeInForce,
    pair_id: Option<String>,
    limit_price: Option<Decimal>,
    /// Stop trigger price while the order is still pending trigger; cleared once
    /// triggered (or `None` for non-stop orders).
    stop_price: Option<Decimal>,
    remaining_qty: Decimal,
    filled_qty: Decimal,
    notional_filled: Decimal,
    submitted_at_ns: i128,
    arrived_at_ns: i128,
    expire_at_ns: Option<i128>,
    queue_ahead: Decimal,
    arrived: bool,
}

#[derive(Clone, Debug)]
struct CandidateOrder {
    order_id: u64,
    request: OrderRequest,
    spec_key: String,
    rounded_qty: Decimal,
    limit_price: Option<Decimal>,
    stop_price: Option<Decimal>,
    reference_price: Decimal,
}

/// Deterministic event-driven backtest engine.
pub struct BacktestEngine {
    config: BacktestConfig,
    contracts: BTreeMap<String, ContractSpec>,
    strategy: Box<dyn Strategy>,
    markets: BTreeMap<String, SymbolMarket>,
    positions: BTreeMap<String, PositionState>,
    cash: Decimal,
    working: BTreeMap<u64, WorkingOrder>,
    working_by_symbol: BTreeMap<String, BTreeSet<u64>>,
    arrival_due: BTreeMap<u64, i128>,
    arrival_queue: BTreeSet<(i128, u64)>,
    expiry_due: BTreeMap<u64, i128>,
    expiry_queue: BTreeSet<(i128, u64)>,
    orders: Vec<OrderReport>,
    order_index: BTreeMap<u64, usize>,
    next_order_id: u64,
    fills: Vec<Fill>,
    next_fill_id: u64,
    equity_curve: Vec<EquityPoint>,
    warnings: Vec<String>,
    events_processed: u64,
    strategy_invocations: u64,
    clock_ns: Option<i128>,
    finished: bool,
}

impl std::fmt::Debug for BacktestEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BacktestEngine")
            .field("config", &self.config)
            .field("strategy", &self.strategy.name())
            .field("contracts", &self.contracts.len())
            .field("markets", &self.markets.len())
            .field("positions", &self.positions.len())
            .field("cash", &self.cash)
            .field("working_orders", &self.working.len())
            .field("orders", &self.orders.len())
            .field("fills", &self.fills.len())
            .field("clock_ns", &self.clock_ns)
            .field("finished", &self.finished)
            .finish()
    }
}

impl BacktestEngine {
    /// Create a new engine, validating configuration and contract specifications.
    pub fn new(
        config: BacktestConfig,
        contracts: Vec<ContractSpec>,
        strategy: Box<dyn Strategy>,
    ) -> Result<Self> {
        config.validate()?;
        let mut contract_map: BTreeMap<String, ContractSpec> = BTreeMap::new();
        for contract in contracts {
            contract.symbol.validate()?;
            let key = contract.symbol.canonical();
            if let Some(perpetual) = &contract.perpetual {
                if config.accounting == AccountingMode::Margin
                    && config.leverage > perpetual.max_leverage
                {
                    return Err(BacktestError::InvalidConfig(format!(
                        "leverage {} exceeds max_leverage {} for {key}",
                        config.leverage, perpetual.max_leverage
                    )));
                }
            }
            if contract_map.insert(key.clone(), contract).is_some() {
                return Err(BacktestError::InvalidConfig(format!(
                    "duplicate contract spec registered for {key}"
                )));
            }
        }
        let initial_cash = config.initial_cash;
        Ok(Self {
            config,
            contracts: contract_map,
            strategy,
            markets: BTreeMap::new(),
            positions: BTreeMap::new(),
            cash: initial_cash,
            working: BTreeMap::new(),
            working_by_symbol: BTreeMap::new(),
            arrival_due: BTreeMap::new(),
            arrival_queue: BTreeSet::new(),
            expiry_due: BTreeMap::new(),
            expiry_queue: BTreeSet::new(),
            orders: Vec::new(),
            order_index: BTreeMap::new(),
            next_order_id: 1,
            fills: Vec::new(),
            next_fill_id: 1,
            equity_curve: Vec::new(),
            warnings: Vec::new(),
            events_processed: 0,
            strategy_invocations: 0,
            clock_ns: None,
            finished: false,
        })
    }

    /// Create an engine with a no-op strategy (useful for data-only replays/tests).
    pub fn with_default_strategy(
        config: BacktestConfig,
        contracts: Vec<ContractSpec>,
    ) -> Result<Self> {
        Self::new(
            config,
            contracts,
            Box::new(crate::strategy::ScriptedTargetStrategy::default()),
        )
    }

    /// Effective configuration.
    #[must_use]
    pub const fn config(&self) -> &BacktestConfig {
        &self.config
    }

    /// Number of input events processed so far.
    #[must_use]
    pub const fn events_processed(&self) -> u64 {
        self.events_processed
    }

    /// Current canonical clock (nanoseconds), if any event has been processed.
    #[must_use]
    pub const fn clock_ns(&self) -> Option<i128> {
        self.clock_ns
    }

    /// Process a batch of events in order (streaming/chunked feeds are equivalent to
    /// one-shot feeds because every event goes through [`Self::process_event`]).
    pub fn process_events<I>(&mut self, events: I) -> Result<()>
    where
        I: IntoIterator<Item = EventEnvelope>,
    {
        for event in events {
            self.process_event(event)?;
        }
        Ok(())
    }

    /// Run a self-contained event list and finalize.
    pub fn run<I>(mut self, events: I) -> Result<BacktestResult>
    where
        I: IntoIterator<Item = EventEnvelope>,
    {
        self.process_events(events)?;
        self.finish()
    }

    /// Process one owned market event (convenience wrapper around
    /// [`Self::process_envelope`]).
    ///
    /// Rejects non-monotonic canonical timestamps with
    /// [`BacktestError::OutOfOrderTimestamp`], validates the envelope and payload, and
    /// requires a registered contract spec for any symbol-bearing event.
    pub fn process_event(&mut self, envelope: EventEnvelope) -> Result<()> {
        self.process_envelope(&envelope)
    }

    /// Process one borrowed market event without cloning its payload.
    ///
    /// This is the zero-copy hot path used by chunked feeds and benchmarks; it has the
    /// same validation and semantics as [`Self::process_event`].
    pub fn process_envelope(&mut self, envelope: &EventEnvelope) -> Result<()> {
        if self.finished {
            return Err(BacktestError::InvalidConfig(
                "backtest engine already finished".into(),
            ));
        }
        envelope.validate()?;
        let payload = &envelope.payload;
        let symbol = payload.symbol().cloned();
        let key = symbol.as_ref().map(InstrumentId::canonical);
        let spec = match (&key, &symbol) {
            (Some(k), Some(_)) => Some(
                self.contracts
                    .get(k)
                    .cloned()
                    .ok_or_else(|| BacktestError::MissingContract { symbol: k.clone() })?,
            ),
            _ => None,
        };
        let offset_ns = symbol
            .as_ref()
            .map_or(0, |s| self.config.clock_offset_ns_for(s));
        let ts_ns = canonical_event_ts(payload, &envelope.timestamps, offset_ns)?;
        if let Some(last) = self.clock_ns {
            if ts_ns < last {
                return Err(BacktestError::OutOfOrderTimestamp {
                    symbol: key.unwrap_or_else(|| "<global>".to_owned()),
                    last_ns: last,
                    received_ns: ts_ns,
                });
            }
        }
        debug!(
            sequence = envelope.sequence,
            symbol = key.as_deref().unwrap_or("<global>"),
            ts_ns = ts_ns,
            "processing backtest event"
        );

        // 1. Timers due strictly before the new event use only pre-event market state.
        self.process_due(ts_ns, false)?;

        // 2. Apply the event payload to market state.
        let (event_kind, book_changed) =
            self.apply_payload(payload, key.as_deref(), symbol.as_ref(), ts_ns)?;

        // 3. Settle perpetual funding across boundaries crossed since this symbol's
        //    previous event, using the mark price updated by this event.
        if let (Some(k), Some(sym), Some(spec)) = (&key, &symbol, &spec) {
            if self.config.funding_enabled && spec.is_perpetual() {
                let mark = self.mark_price_for(k)?;
                self.settle_funding(k, sym, spec, mark, floor_ms(ts_ns))?;
            }
        }

        // 4. Market data can trigger fills for resting limit orders.
        if let Some(k) = &key {
            match payload {
                MarketEvent::Candle(candle) => self.trigger_candle_fills(k, candle, ts_ns)?,
                MarketEvent::TradeTick(trade) => self.trigger_trade_fills(k, trade, ts_ns)?,
                MarketEvent::OrderBookSnapshot(_) if book_changed => {
                    self.trigger_book_fills(k, ts_ns, true)?;
                }
                MarketEvent::OrderBookDelta(_) if book_changed => {
                    self.trigger_book_fills(k, ts_ns, false)?;
                }
                _ => {}
            }
        }

        // 5. Timers due exactly at this event's canonical timestamp.
        self.process_due(ts_ns, true)?;

        // 6. Margin check before the strategy observes the portfolio.
        self.check_liquidation(ts_ns)?;

        // 7. Strategy decision and order submission.
        if let (Some(k), Some(sym)) = (&key, &symbol) {
            self.invoke_strategy(envelope, k, sym, ts_ns, event_kind)?;
            // 8. Orders with zero latency arrive immediately at this timestamp.
            self.process_due(ts_ns, true)?;
            // 9. Margin check after new orders/fills.
            self.check_liquidation(ts_ns)?;
        }

        // 10. Mark-to-market observation (optional per-event equity curve).
        if self.config.record_equity_curve {
            self.record_equity_point(ts_ns)?;
        }

        self.clock_ns = Some(ts_ns);
        self.events_processed += 1;
        Ok(())
    }

    /// Finalize working orders and compute metrics + replay hash.
    pub fn finish(&mut self) -> Result<BacktestResult> {
        if self.finished {
            return Err(BacktestError::InvalidConfig(
                "backtest engine already finished".into(),
            ));
        }
        let final_ts = self.clock_ns.unwrap_or(0);
        let working_ids: Vec<u64> = self.working.keys().copied().collect();
        for order_id in working_ids {
            let Some(order) = self.take_working(order_id) else {
                continue;
            };
            if order.remaining_qty.is_zero() {
                continue;
            }
            let report = self.report_mut(order_id)?;
            report.status = OrderStatus::Canceled;
            report.cancel_reason = Some(CancelReason::BacktestEnd);
            report.completed_at_ns = Some(final_ts);
        }
        self.orders.sort_by_key(|order| order.order_id);

        let mut final_positions = Vec::with_capacity(self.positions.len());
        for (key, position) in &self.positions {
            let mark = match self.mark_price_for(key)? {
                Some(price) => price,
                None => position.entry_price,
            };
            let side = if position.quantity > Decimal::ZERO {
                PositionSide::Long
            } else if position.quantity < Decimal::ZERO {
                PositionSide::Short
            } else {
                PositionSide::Flat
            };
            final_positions.push(PositionSnapshot {
                symbol: self.symbol_for_key(key)?,
                side,
                quantity: position.quantity,
                entry_price: position.entry_price,
                realized_pnl: position.realized_pnl,
                unrealized_pnl: unrealized_pnl(position, mark)?,
                multiplier: position.multiplier,
            });
        }
        if !self.config.record_equity_curve {
            // Keep one final observation so `final_equity`/`num_bars` stay defined.
            self.equity_curve.clear();
            if let Some(ts_ns) = self.clock_ns {
                self.record_equity_point(ts_ns)?;
            }
        }
        let (final_equity, _, _) = self.account_equity()?;
        let metrics = compute_metrics(
            &self.equity_curve,
            &self.fills,
            &self.orders,
            self.config.initial_cash,
            self.config.bars_per_year,
            self.config.risk_free_rate_per_bar,
        )?;
        let mut result = BacktestResult {
            replay_hash: String::new(),
            initial_cash: self.config.initial_cash,
            final_cash: self.cash,
            final_equity,
            final_positions,
            fills: self.fills.clone(),
            orders: self.orders.clone(),
            equity_curve: self.equity_curve.clone(),
            metrics,
            warnings: self.warnings.clone(),
            events_processed: self.events_processed,
            strategy_invocations: self.strategy_invocations,
        };
        result.replay_hash = compute_replay_hash(&result);
        self.finished = true;
        info!(
            replay_hash = %result.replay_hash,
            events = result.events_processed,
            orders = result.orders.len(),
            fills = result.fills.len(),
            final_equity = %result.final_equity,
            "backtest finished"
        );
        Ok(result)
    }

    // ------------------------------------------------------------------
    // Market state
    // ------------------------------------------------------------------

    fn market_mut(&mut self, key: &str, symbol: &InstrumentId) -> &mut SymbolMarket {
        self.markets
            .entry(key.to_owned())
            .or_insert_with(|| SymbolMarket::new(symbol.clone()))
    }

    fn mark_price_for(&self, key: &str) -> Result<Option<Decimal>> {
        let Some(market) = self.markets.get(key) else {
            return Ok(None);
        };
        if let Some(price) = market.last_price {
            return Ok(Some(price));
        }
        if let Some(book) = &market.book {
            if book.is_usable() {
                if let (Some((bid, _)), Some((ask, _))) = (book.best_bid(), book.best_ask()) {
                    let sum = add(bid.value(), ask.value())?;
                    return Ok(Some(div(sum, Decimal::TWO)?));
                }
            }
        }
        Ok(None)
    }

    fn symbol_for_key(&self, key: &str) -> Result<InstrumentId> {
        if let Some(market) = self.markets.get(key) {
            return Ok(market.symbol.clone());
        }
        self.contracts
            .get(key)
            .map(|spec| spec.symbol.clone())
            .ok_or_else(|| BacktestError::MissingContract {
                symbol: key.to_owned(),
            })
    }

    fn apply_payload(
        &mut self,
        payload: &MarketEvent,
        key: Option<&str>,
        symbol: Option<&InstrumentId>,
        ts_ns: i128,
    ) -> Result<(MarketEventKind, bool)> {
        match payload {
            MarketEvent::Candle(candle) => {
                validate_candle(candle)?;
                if let (Some(k), Some(sym)) = (key, symbol) {
                    let market = self.market_mut(k, sym);
                    market.last_price = Some(candle.close.value());
                    market.last_candle = Some(candle.clone());
                }
                Ok((MarketEventKind::Candle, false))
            }
            MarketEvent::TradeTick(trade) => {
                if !trade.price.is_positive() || !trade.quantity.is_positive() {
                    return Err(BacktestError::Event(QuantError::InvalidEvent(
                        "trade tick price and quantity must be positive".into(),
                    )));
                }
                if let (Some(k), Some(sym)) = (key, symbol) {
                    let market = self.market_mut(k, sym);
                    market.last_price = Some(trade.price.value());
                    market.last_trade = Some(trade.clone());
                }
                Ok((MarketEventKind::Trade, false))
            }
            MarketEvent::FundingEvent(funding) => {
                if let (Some(k), Some(sym)) = (key, symbol) {
                    let market = self.market_mut(k, sym);
                    market
                        .funding_history
                        .push((floor_ms(ts_ns), funding.funding_rate));
                    market.last_funding_rate = Some(funding.funding_rate);
                }
                Ok((MarketEventKind::Funding, false))
            }
            MarketEvent::OrderBookSnapshot(snapshot) => {
                let (Some(k), Some(sym)) = (key, symbol) else {
                    return Ok((MarketEventKind::BookSnapshot, false));
                };
                let policy = self.config.sequence_policy_for(sym);
                let market = self.market_mut(k, sym);
                let book = market
                    .book
                    .get_or_insert_with(|| L2OrderBook::with_policy(sym.clone(), policy));
                book.apply_snapshot(snapshot)?;
                debug!(
                    symbol = %k,
                    sequence = ?snapshot.sequence,
                    "applied book snapshot"
                );
                market.refresh_book_view();
                Ok((MarketEventKind::BookSnapshot, true))
            }
            MarketEvent::OrderBookDelta(delta) => {
                let (Some(k), Some(sym)) = (key, symbol) else {
                    return Ok((MarketEventKind::BookDelta, false));
                };
                let policy = self.config.sequence_policy_for(sym);
                let market = self.market_mut(k, sym);
                let book = market
                    .book
                    .get_or_insert_with(|| L2OrderBook::with_policy(sym.clone(), policy));
                let outcome = book.apply_delta(delta)?;
                let applied = matches!(outcome, ApplyOutcome::Applied);
                if applied {
                    debug!(symbol = %k, u = delta.last_update_id, "applied book delta");
                }
                market.refresh_book_view();
                match outcome {
                    ApplyOutcome::Applied => {}
                    ApplyOutcome::DuplicateOrStale => {
                        debug!(
                            symbol = %k,
                            u = delta.last_update_id,
                            "ignored stale or duplicate book delta"
                        );
                    }
                    ApplyOutcome::RequiresSnapshot => {
                        self.warnings.push(format!(
                            "order book delta ignored for {k} at {ts_ns} ns: snapshot required"
                        ));
                    }
                    ApplyOutcome::Gap(gap) => {
                        self.warnings.push(format!(
                            "order book gap for {k} at {ts_ns} ns: expected_sequence={} received_sequence={} missing_count={}",
                            gap.expected_sequence, gap.received_sequence, gap.missing_count
                        ));
                    }
                }
                Ok((MarketEventKind::BookDelta, applied))
            }
            MarketEvent::Gap(gap) => {
                if let (Some(k), Some(sym)) = (key, symbol) {
                    let policy = self.config.sequence_policy_for(sym);
                    let market = self.market_mut(k, sym);
                    // A reported gap invalidates the book until a fresh snapshot arrives.
                    market.book = Some(L2OrderBook::with_policy(sym.clone(), policy));
                    market.book_view = Some(BookView {
                        usable: false,
                        bids: Vec::new(),
                        asks: Vec::new(),
                    });
                    self.warnings.push(format!(
                        "sequence gap reported for {k} at {ts_ns} ns: expected_sequence={} received_sequence={} missing_count={}; order book invalidated",
                        gap.expected_sequence, gap.received_sequence, gap.missing_count
                    ));
                }
                Ok((MarketEventKind::Gap, false))
            }
            MarketEvent::ConnectionState(state) => {
                debug!(
                    symbol = key.unwrap_or("<global>"),
                    state = ?state.state,
                    "connection state event"
                );
                Ok((MarketEventKind::ConnectionState, false))
            }
            MarketEvent::OpenInterest(open_interest) => {
                debug!(
                    symbol = key.unwrap_or("<global>"),
                    open_interest = %open_interest.open_interest,
                    "open interest event"
                );
                Ok((MarketEventKind::OpenInterest, false))
            }
            MarketEvent::Liquidation(liquidation) => {
                if let (Some(k), Some(sym)) = (key, symbol) {
                    let market = self.market_mut(k, sym);
                    market.last_price = Some(liquidation.price.value());
                }
                Ok((MarketEventKind::Liquidation, false))
            }
            MarketEvent::InstrumentMetadata(metadata) => {
                debug!(
                    symbol = key.unwrap_or("<global>"),
                    status = %metadata.status,
                    source = %metadata.source,
                    "instrument metadata event"
                );
                Ok((MarketEventKind::InstrumentMetadata, false))
            }
        }
    }

    // ------------------------------------------------------------------
    // Funding
    // ------------------------------------------------------------------

    fn settle_funding(
        &mut self,
        key: &str,
        symbol: &InstrumentId,
        spec: &ContractSpec,
        mark_price: Option<Decimal>,
        now_ms: i128,
    ) -> Result<()> {
        let Some(perpetual) = &spec.perpetual else {
            return Ok(());
        };
        let interval_ms = i128::from(perpetual.funding.interval_hours) * 3_600_000;
        let Some(market) = self.markets.get_mut(key) else {
            return Ok(());
        };
        let previous_ms = market.last_funding_ts_ms;
        market.last_funding_ts_ms = Some(now_ms);
        let boundaries = settlement_boundaries_crossed(previous_ms, now_ms, interval_ms)?;
        if boundaries.is_empty() {
            return Ok(());
        }
        let Some(mark_price) = mark_price else {
            return Ok(());
        };
        let position_quantity = self
            .positions
            .get(key)
            .map_or(Decimal::ZERO, |position| position.quantity);
        if position_quantity.is_zero() {
            return Ok(());
        }
        let cap = perpetual.funding.funding_rate_cap;
        let assumed_rate = self.config.assumed_funding_rate;
        let multiplier = perpetual.contract_multiplier;
        let history = self
            .markets
            .get(key)
            .map(|m| m.funding_history.clone())
            .unwrap_or_default();
        for boundary_ms in boundaries {
            let mut rate = rate_at_or_before(&history, boundary_ms, assumed_rate);
            if let Some(cap) = cap {
                rate = std::cmp::max(neg(cap)?, std::cmp::min(cap, rate));
            }
            let payment = mul(mul(mul(position_quantity, mark_price)?, multiplier)?, rate)?;
            self.cash = sub(self.cash, payment)?;
            if let Some(position) = self.positions.get_mut(key) {
                position.realized_pnl = sub(position.realized_pnl, payment)?;
            }
            let fill_id = self.next_fill_id;
            self.next_fill_id += 1;
            let boundary_ns = boundary_ms
                .checked_mul(NS_PER_MS)
                .ok_or_else(|| BacktestError::Arithmetic("funding boundary ns overflow".into()))?;
            self.fills.push(Fill {
                fill_id,
                kind: FillKind::Funding,
                order_id: None,
                pair_id: None,
                symbol: symbol.clone(),
                ts_ns: boundary_ns,
                side: None,
                quantity: abs(position_quantity)?,
                price: mark_price,
                fee: Decimal::ZERO,
                realized_pnl: neg(payment)?,
                is_maker: false,
                submitted_at_ns: None,
                arrived_at_ns: None,
                reason: None,
            });
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Timers / order arrival & expiry
    // ------------------------------------------------------------------

    fn process_due(&mut self, ts_ns: i128, exact: bool) -> Result<()> {
        loop {
            let matches = |due_ns: i128| {
                if exact {
                    due_ns == ts_ns
                } else {
                    due_ns < ts_ns
                }
            };
            let arrival = self.arrival_queue.first().copied();
            let expiry = self.expiry_queue.first().copied();
            let next = match (arrival, expiry) {
                (Some((a_due, a_id)), Some((e_due, e_id))) => {
                    let a_matches = matches(a_due);
                    let e_matches = matches(e_due);
                    if a_matches && (!e_matches || (a_due, 0_u8, a_id) <= (e_due, 1_u8, e_id)) {
                        Some((a_due, 0_u8, a_id))
                    } else if e_matches {
                        Some((e_due, 1_u8, e_id))
                    } else {
                        None
                    }
                }
                (Some((a_due, a_id)), None) if matches(a_due) => Some((a_due, 0_u8, a_id)),
                (None, Some((e_due, e_id))) if matches(e_due) => Some((e_due, 1_u8, e_id)),
                _ => None,
            };
            let Some((due_ns, priority, order_id)) = next else {
                break;
            };
            if priority == 0 {
                self.process_arrival(order_id, due_ns)?;
            } else {
                self.process_expiry(order_id, due_ns)?;
            }
        }
        Ok(())
    }

    /// Insert a working order and register its arrival/expiry timer and symbol index.
    fn insert_working(&mut self, order: WorkingOrder) {
        let order_id = order.order_id;
        self.unregister_timers(order_id);
        self.working_by_symbol
            .entry(order.symbol.canonical())
            .or_default()
            .insert(order_id);
        if !order.arrived {
            self.arrival_due.insert(order_id, order.arrived_at_ns);
            self.arrival_queue.insert((order.arrived_at_ns, order_id));
        } else if let Some(expire_at_ns) = order.expire_at_ns {
            self.expiry_due.insert(order_id, expire_at_ns);
            self.expiry_queue.insert((expire_at_ns, order_id));
        }
        self.working.insert(order_id, order);
    }

    /// Remove a working order, its timer registrations and symbol index entry.
    fn take_working(&mut self, order_id: u64) -> Option<WorkingOrder> {
        let order = self.working.remove(&order_id)?;
        self.unregister_timers(order_id);
        if let Some(ids) = self.working_by_symbol.get_mut(&order.symbol.canonical()) {
            ids.remove(&order_id);
        }
        Some(order)
    }

    fn unregister_timers(&mut self, order_id: u64) {
        if let Some(due_ns) = self.arrival_due.remove(&order_id) {
            self.arrival_queue.remove(&(due_ns, order_id));
        }
        if let Some(due_ns) = self.expiry_due.remove(&order_id) {
            self.expiry_queue.remove(&(due_ns, order_id));
        }
    }

    fn process_expiry(&mut self, order_id: u64, ts_ns: i128) -> Result<()> {
        let Some(order) = self.take_working(order_id) else {
            // Defensive cleanup: drop any stale queue entry.
            self.unregister_timers(order_id);
            return Ok(());
        };
        if !order.arrived || order.remaining_qty.is_zero() {
            self.insert_working(order);
            return Ok(());
        }
        let report = self.report_mut(order_id)?;
        report.status = OrderStatus::Expired;
        report.cancel_reason = Some(CancelReason::TtlExpired);
        report.completed_at_ns = Some(ts_ns);
        Ok(())
    }

    fn process_arrival(&mut self, order_id: u64, ts_ns: i128) -> Result<()> {
        let Some(mut order) = self.take_working(order_id) else {
            // Defensive cleanup: drop any stale queue entry.
            self.unregister_timers(order_id);
            return Ok(());
        };
        order.arrived = true;
        if order.stop_price.is_some() {
            // Stop orders wait in the pending-stop state until the trigger condition
            // is observed (candle range or trade price); no TTL runs while pending.
            self.insert_working(order);
            return Ok(());
        }
        self.execute_arrived_order(order, ts_ns)
    }

    /// Execute an arrived (or just-triggered) order at `ts_ns`.
    fn execute_arrived_order(&mut self, mut order: WorkingOrder, ts_ns: i128) -> Result<()> {
        let order_id = order.order_id;
        let key = order.symbol.canonical();
        let mark_price = self.mark_price_for(&key)?;
        let book_levels = self.usable_book_levels(&key);
        let book_usable = book_levels.is_some();
        let candle = self.markets.get(&key).and_then(|m| m.last_candle.clone());
        let own_level_qty = if book_usable {
            self.markets
                .get(&key)
                .and_then(|m| m.book.as_ref())
                .map_or(Decimal::ZERO, |book| {
                    book_level_qty(book, order.side, order.limit_price.unwrap_or_default())
                })
        } else {
            Decimal::ZERO
        };

        let mut slices: Vec<PlannedSlice> = Vec::new();
        let mut rest_queue = if book_usable {
            own_level_qty
        } else {
            Decimal::ZERO
        };
        let mut no_reference_price = false;

        match order.order_type {
            OrderType::Market => {
                if let Some((bids, asks)) = &book_levels {
                    let levels = if order.side == OrderSide::Buy {
                        asks
                    } else {
                        bids
                    };
                    let mut remaining = order.remaining_qty;
                    for (price, quantity) in levels {
                        if remaining <= Decimal::ZERO {
                            break;
                        }
                        let take = std::cmp::min(remaining, *quantity);
                        if take > Decimal::ZERO {
                            slices.push(PlannedSlice {
                                quantity: take,
                                price: *price,
                                is_maker: false,
                            });
                            remaining = sub(remaining, take)?;
                        }
                    }
                } else if let Some(reference) = mark_price {
                    let price = apply_slippage(
                        order.side,
                        reference,
                        self.config.slippage.fallback_slippage_bps,
                    )?;
                    slices.push(PlannedSlice {
                        quantity: order.remaining_qty,
                        price,
                        is_maker: false,
                    });
                } else {
                    no_reference_price = true;
                }
            }
            OrderType::Limit => {
                let limit = order.limit_price.ok_or_else(|| {
                    BacktestError::InvalidConfig(format!(
                        "working limit order {order_id} is missing a limit price"
                    ))
                })?;
                if let Some((bids, asks)) = &book_levels {
                    let levels = if order.side == OrderSide::Buy {
                        asks
                    } else {
                        bids
                    };
                    let mut remaining = order.remaining_qty;
                    for (price, quantity) in levels {
                        let crosses = if order.side == OrderSide::Buy {
                            *price <= limit
                        } else {
                            *price >= limit
                        };
                        if !crosses {
                            break;
                        }
                        if remaining <= Decimal::ZERO {
                            break;
                        }
                        let take = std::cmp::min(remaining, *quantity);
                        if take > Decimal::ZERO {
                            slices.push(PlannedSlice {
                                quantity: take,
                                price: *price,
                                is_maker: false,
                            });
                            remaining = sub(remaining, take)?;
                        }
                    }
                }
                if slices.is_empty() && self.config.allow_candle_range_fills {
                    if let Some(candle) = &candle {
                        if candle.low.value() <= limit && limit <= candle.high.value() {
                            let volume = candle.volume.value();
                            let queue = if book_usable {
                                own_level_qty
                            } else {
                                Decimal::ZERO
                            };
                            if queue > Decimal::ZERO && volume <= queue {
                                rest_queue = sub(queue, volume)?;
                            } else {
                                rest_queue = Decimal::ZERO;
                                slices.push(PlannedSlice {
                                    quantity: order.remaining_qty,
                                    price: limit,
                                    is_maker: true,
                                });
                            }
                        }
                    }
                }
            }
        }

        if no_reference_price {
            self.mark_order_rejected(
                &order,
                RejectReason::InvalidOrder,
                "no reference price available at order arrival".into(),
                ts_ns,
            )?;
            return Ok(());
        }

        let planned_qty = slices
            .iter()
            .try_fold(Decimal::ZERO, |acc, slice| add(acc, slice.quantity))?;
        if order.time_in_force == TimeInForce::Fok && planned_qty < order.remaining_qty {
            self.mark_order_rejected(
                &order,
                RejectReason::FokUnfillable,
                "FOK order could not be filled in full immediately".into(),
                ts_ns,
            )?;
            return Ok(());
        }

        for slice in slices {
            self.apply_trade_fill(
                &mut order,
                slice.quantity,
                slice.price,
                slice.is_maker,
                ts_ns,
            )?;
        }

        if order.remaining_qty.is_zero() {
            return Ok(());
        }

        match (order.order_type, order.time_in_force) {
            (OrderType::Market, _) => {
                let report = self.report_mut(order.order_id)?;
                report.status = OrderStatus::Canceled;
                report.cancel_reason = Some(CancelReason::InsufficientLiquidity);
                report.completed_at_ns = Some(ts_ns);
            }
            (OrderType::Limit, TimeInForce::Ioc) => {
                let report = self.report_mut(order.order_id)?;
                report.status = OrderStatus::Canceled;
                report.cancel_reason = Some(CancelReason::IocRemainder);
                report.completed_at_ns = Some(ts_ns);
            }
            (OrderType::Limit, TimeInForce::Gtc) => {
                order.queue_ahead = rest_queue;
                order.expire_at_ns = match self.config.order_ttl_ms {
                    Some(ttl_ms) => {
                        let ttl_ns = i128::from(ttl_ms)
                            .checked_mul(NS_PER_MS)
                            .ok_or_else(|| BacktestError::Arithmetic("ttl ns overflow".into()))?;
                        Some(ts_ns.checked_add(ttl_ns).ok_or_else(|| {
                            BacktestError::Arithmetic("ttl expiry overflow".into())
                        })?)
                    }
                    None => None,
                };
                self.insert_working(order);
            }
            (OrderType::Limit, TimeInForce::Fok) => {
                // FOK orders that reach here filled in full above.
                debug!(order_id = order.order_id, "FOK limit filled");
            }
        }
        Ok(())
    }

    fn usable_book_levels(&self, key: &str) -> Option<BookLevels> {
        let book = self.markets.get(key)?.book.as_ref()?;
        if !book.is_usable() {
            return None;
        }
        let bids = book
            .top_bids(usize::MAX)
            .into_iter()
            .map(|level| (level.price.value(), level.quantity.value()))
            .collect();
        let asks = book
            .top_asks(usize::MAX)
            .into_iter()
            .map(|level| (level.price.value(), level.quantity.value()))
            .collect();
        Some((bids, asks))
    }

    fn resting_limit_ids(&self, key: &str) -> Vec<u64> {
        let Some(order_ids) = self.working_by_symbol.get(key) else {
            return Vec::new();
        };
        order_ids
            .iter()
            .filter_map(|order_id| {
                self.working.get(order_id).and_then(|order| {
                    (order.arrived
                        && order.order_type == OrderType::Limit
                        && order.remaining_qty > Decimal::ZERO)
                        .then_some(*order_id)
                })
            })
            .collect()
    }

    // ------------------------------------------------------------------
    // Resting limit triggers
    // ------------------------------------------------------------------

    fn trigger_candle_fills(&mut self, key: &str, candle: &Candle, ts_ns: i128) -> Result<()> {
        if !self.config.allow_candle_range_fills {
            return Ok(());
        }
        let low = candle.low.value();
        let high = candle.high.value();
        let volume = candle.volume.value();
        for order_id in self.resting_limit_ids(key) {
            let Some(mut order) = self.take_working(order_id) else {
                continue;
            };
            let Some(limit) = order.limit_price else {
                self.insert_working(order);
                continue;
            };
            if low <= limit && limit <= high {
                let mut fill = false;
                if order.queue_ahead > Decimal::ZERO {
                    if volume <= order.queue_ahead {
                        order.queue_ahead = sub(order.queue_ahead, volume)?;
                    } else {
                        order.queue_ahead = Decimal::ZERO;
                        fill = true;
                    }
                } else {
                    fill = true;
                }
                if fill {
                    let quantity = order.remaining_qty;
                    self.apply_trade_fill(&mut order, quantity, limit, true, ts_ns)?;
                }
            }
            if order.remaining_qty > Decimal::ZERO {
                self.insert_working(order);
            }
        }
        self.trigger_stops_on_candle(key, candle, ts_ns)?;
        Ok(())
    }

    fn trigger_trade_fills(&mut self, key: &str, trade: &TradeTick, ts_ns: i128) -> Result<()> {
        let trade_price = trade.price.value();
        let trade_quantity = trade.quantity.value();
        for order_id in self.resting_limit_ids(key) {
            let Some(mut order) = self.take_working(order_id) else {
                continue;
            };
            let Some(limit) = order.limit_price else {
                self.insert_working(order);
                continue;
            };
            let price_matches = if order.side == OrderSide::Buy {
                trade_price <= limit
            } else {
                trade_price >= limit
            };
            if price_matches {
                let mut available = trade_quantity;
                if order.queue_ahead > Decimal::ZERO {
                    if available <= order.queue_ahead {
                        order.queue_ahead = sub(order.queue_ahead, available)?;
                        available = Decimal::ZERO;
                    } else {
                        available = sub(available, order.queue_ahead)?;
                        order.queue_ahead = Decimal::ZERO;
                    }
                }
                if available > Decimal::ZERO {
                    let quantity = std::cmp::min(order.remaining_qty, available);
                    self.apply_trade_fill(&mut order, quantity, limit, true, ts_ns)?;
                }
            }
            if order.remaining_qty > Decimal::ZERO {
                self.insert_working(order);
            }
        }
        self.trigger_stops_on_trade(key, trade, ts_ns)?;
        Ok(())
    }

    /// Trigger pending stop orders for `key` using a candle's high/low range.
    fn trigger_stops_on_candle(&mut self, key: &str, candle: &Candle, ts_ns: i128) -> Result<()> {
        let low = candle.low.value();
        let high = candle.high.value();
        self.trigger_pending_stops(key, ts_ns, |side, stop| match side {
            OrderSide::Buy => high >= stop,
            OrderSide::Sell => low <= stop,
        })
    }

    /// Trigger pending stop orders for `key` using a trade price.
    fn trigger_stops_on_trade(&mut self, key: &str, trade: &TradeTick, ts_ns: i128) -> Result<()> {
        let price = trade.price.value();
        self.trigger_pending_stops(key, ts_ns, |side, stop| match side {
            OrderSide::Buy => price >= stop,
            OrderSide::Sell => price <= stop,
        })
    }

    fn trigger_pending_stops<F>(&mut self, key: &str, ts_ns: i128, armed: F) -> Result<()>
    where
        F: Fn(OrderSide, Decimal) -> bool,
    {
        let triggered: Vec<u64> = self
            .working_by_symbol
            .get(key)
            .map(|ids| {
                ids.iter()
                    .copied()
                    .filter(|order_id| {
                        self.working.get(order_id).is_some_and(|order| {
                            order.arrived
                                && order.remaining_qty > Decimal::ZERO
                                && order.stop_price.is_some_and(|stop| armed(order.side, stop))
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        for order_id in triggered {
            let Some(mut order) = self.take_working(order_id) else {
                continue;
            };
            debug!(
                order_id,
                symbol = %order.symbol.canonical(),
                "stop order triggered"
            );
            order.stop_price = None;
            self.execute_arrived_order(order, ts_ns)?;
        }
        Ok(())
    }

    fn trigger_book_fills(&mut self, key: &str, ts_ns: i128, snapshot_applied: bool) -> Result<()> {
        let Some(book) = self.markets.get(key).and_then(|m| m.book.clone()) else {
            return Ok(());
        };
        if !book.is_usable() {
            return Ok(());
        }
        for order_id in self.resting_limit_ids(key) {
            let Some(mut order) = self.take_working(order_id) else {
                continue;
            };
            let Some(limit) = order.limit_price else {
                self.insert_working(order);
                continue;
            };
            let own_level = book_level_qty(&book, order.side, limit);
            if snapshot_applied {
                order.queue_ahead = own_level;
            } else {
                order.queue_ahead = std::cmp::min(order.queue_ahead, own_level);
            }
            let opposite = if order.side == OrderSide::Buy {
                book.best_ask()
            } else {
                book.best_bid()
            };
            if let Some((opposite_price, opposite_quantity)) = opposite {
                let crosses = if order.side == OrderSide::Buy {
                    opposite_price.value() <= limit
                } else {
                    opposite_price.value() >= limit
                };
                if crosses {
                    let mut available = opposite_quantity.value();
                    if order.queue_ahead > Decimal::ZERO {
                        if available <= order.queue_ahead {
                            order.queue_ahead = sub(order.queue_ahead, available)?;
                            available = Decimal::ZERO;
                        } else {
                            available = sub(available, order.queue_ahead)?;
                            order.queue_ahead = Decimal::ZERO;
                        }
                    }
                    if available > Decimal::ZERO {
                        let quantity = std::cmp::min(order.remaining_qty, available);
                        self.apply_trade_fill(&mut order, quantity, limit, true, ts_ns)?;
                    }
                }
            }
            if order.remaining_qty > Decimal::ZERO {
                self.insert_working(order);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Fills and accounting
    // ------------------------------------------------------------------

    fn apply_trade_fill(
        &mut self,
        order: &mut WorkingOrder,
        quantity: Decimal,
        price: Decimal,
        is_maker: bool,
        ts_ns: i128,
    ) -> Result<()> {
        if quantity <= Decimal::ZERO {
            return Ok(());
        }
        let key = order.symbol.canonical();
        let spec =
            self.contracts
                .get(&key)
                .cloned()
                .ok_or_else(|| BacktestError::MissingContract {
                    symbol: key.clone(),
                })?;
        let multiplier = contract_multiplier(&spec);
        let margin_perp = self.config.accounting == AccountingMode::Margin && spec.is_perpetual();
        let signed_delta = if order.side == OrderSide::Buy {
            quantity
        } else {
            neg(quantity)?
        };
        let fee_rate = self.config.fee_schedule.fee_rate(is_maker);
        let fee = mul(mul(mul(quantity, price)?, fee_rate)?, multiplier)?;
        let realized = {
            let position = self
                .positions
                .entry(key)
                .or_insert_with(|| PositionState::new(multiplier));
            position.multiplier = multiplier;
            apply_fill_to_position(position, signed_delta, price, multiplier)?
        };
        if margin_perp {
            self.cash = sub(add(self.cash, realized)?, fee)?;
        } else {
            let notional = mul(mul(signed_delta, price)?, multiplier)?;
            self.cash = sub(sub(self.cash, notional)?, fee)?;
        }

        order.remaining_qty = sub(order.remaining_qty, quantity)?;
        order.filled_qty = add(order.filled_qty, quantity)?;
        order.notional_filled = add(order.notional_filled, mul(quantity, price)?)?;

        let fill_id = self.next_fill_id;
        self.next_fill_id += 1;
        self.fills.push(Fill {
            fill_id,
            kind: FillKind::Trade,
            order_id: Some(order.order_id),
            pair_id: order.pair_id.clone(),
            symbol: order.symbol.clone(),
            ts_ns,
            side: Some(order.side),
            quantity,
            price,
            fee,
            realized_pnl: realized,
            is_maker,
            submitted_at_ns: Some(order.submitted_at_ns),
            arrived_at_ns: Some(order.arrived_at_ns),
            reason: None,
        });

        let average_price = div(order.notional_filled, order.filled_qty)?;
        let report = self.report_mut(order.order_id)?;
        report.filled_quantity = order.filled_qty;
        report.average_fill_price = Some(average_price);
        report.fill_count += 1;
        if order.remaining_qty.is_zero() {
            report.status = OrderStatus::Filled;
            report.completed_at_ns = Some(ts_ns);
        } else {
            report.status = OrderStatus::PartiallyFilled;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Risk, liquidation, portfolio
    // ------------------------------------------------------------------

    /// Estimated cross-margin liquidation price for a perpetual position in
    /// [`AccountingMode::Margin`], holding all other positions at their current mark
    /// prices and treating spot positions as cross-margin collateral.
    ///
    /// Solves `equity(p) = maintenance_margin(p)` for `p`, where only this symbol's
    /// mark moves:
    ///
    /// `p * (q * mult - |q| * mult * mmr) = q * mult * entry - (cash + other_unrealized + spot_value - other_maintenance)`
    ///
    /// Returns `None` in cash mode, for spot/flat symbols, or when the solved price
    /// is non-positive. This is an analytical single-position estimate, not an
    /// exchange liquidation engine (no tiered maintenance schedule or ADL; see
    /// `docs/p6/DESIGN.md`).
    /// Current account/position snapshot at the engine's mark prices.
    ///
    /// Exposes the same [`PortfolioView`] passed to strategies, which is useful for
    /// inspecting cash, equity, margin usage and open orders between events.
    pub fn portfolio_snapshot(&self) -> Result<PortfolioView> {
        self.portfolio_view()
    }

    pub fn estimated_liquidation_price(&self, symbol: &InstrumentId) -> Result<Option<Decimal>> {
        self.liquidation_price_for(&symbol.canonical())
    }

    fn liquidation_price_for(&self, key: &str) -> Result<Option<Decimal>> {
        if self.config.accounting != AccountingMode::Margin {
            return Ok(None);
        }
        let Some(position) = self.positions.get(key) else {
            return Ok(None);
        };
        if position.quantity.is_zero() {
            return Ok(None);
        }
        let Some(perpetual) = self
            .contracts
            .get(key)
            .and_then(|spec| spec.perpetual.as_ref())
        else {
            return Ok(None);
        };
        let mut other_unrealized = Decimal::ZERO;
        let mut other_maintenance = Decimal::ZERO;
        let mut spot_value = Decimal::ZERO;
        for (other_key, other) in &self.positions {
            if other_key == key || other.quantity.is_zero() {
                continue;
            }
            let mark = match self.mark_price_for(other_key)? {
                Some(price) => price,
                None => other.entry_price,
            };
            if let Some(other_perpetual) = self
                .contracts
                .get(other_key)
                .and_then(|spec| spec.perpetual.as_ref())
            {
                other_unrealized = add(other_unrealized, unrealized_pnl(other, mark)?)?;
                let notional = abs(mul(mul(other.quantity, mark)?, other.multiplier)?)?;
                other_maintenance = add(
                    other_maintenance,
                    mul(notional, other_perpetual.maintenance_margin_rate)?,
                )?;
            } else {
                let value = mul(mul(other.quantity, mark)?, other.multiplier)?;
                spot_value = add(spot_value, value)?;
            }
        }
        let quantity = position.quantity;
        let multiplier = position.multiplier;
        let signed_entry = mul(mul(quantity, multiplier)?, position.entry_price)?;
        let base = sub(
            add(add(self.cash, other_unrealized)?, spot_value)?,
            other_maintenance,
        )?;
        let numerator = sub(signed_entry, base)?;
        let signed_notional = mul(quantity, multiplier)?;
        let maintenance_per_unit = mul(
            mul(abs(quantity)?, multiplier)?,
            perpetual.maintenance_margin_rate,
        )?;
        let denominator = sub(signed_notional, maintenance_per_unit)?;
        if denominator.is_zero() {
            return Ok(None);
        }
        let price = div(numerator, denominator)?;
        Ok((price > Decimal::ZERO).then_some(price))
    }

    fn account_equity(&self) -> Result<(Decimal, Decimal, Decimal)> {
        let margin_mode = self.config.accounting == AccountingMode::Margin;
        let mut spot_value = Decimal::ZERO;
        let mut perp_unrealized = Decimal::ZERO;
        let mut total_unrealized = Decimal::ZERO;
        let mut margin_used = Decimal::ZERO;
        for (key, position) in &self.positions {
            if position.quantity.is_zero() {
                continue;
            }
            let mark = match self.mark_price_for(key)? {
                Some(price) => price,
                None => position.entry_price,
            };
            let unrealized = unrealized_pnl(position, mark)?;
            total_unrealized = add(total_unrealized, unrealized)?;
            let is_perpetual = self
                .contracts
                .get(key)
                .is_some_and(ContractSpec::is_perpetual);
            if margin_mode && is_perpetual {
                perp_unrealized = add(perp_unrealized, unrealized)?;
                let notional = abs(mul(mul(position.quantity, mark)?, position.multiplier)?)?;
                margin_used = add(margin_used, div(notional, self.config.leverage)?)?;
            } else {
                let value = mul(mul(position.quantity, mark)?, position.multiplier)?;
                spot_value = add(spot_value, value)?;
            }
        }
        let equity = if margin_mode {
            add(add(self.cash, spot_value)?, perp_unrealized)?
        } else {
            add(self.cash, spot_value)?
        };
        Ok((equity, total_unrealized, margin_used))
    }

    fn portfolio_view(&self) -> Result<PortfolioView> {
        let (equity, unrealized, margin_used) = self.account_equity()?;
        let margin_mode = self.config.accounting == AccountingMode::Margin;
        let mut realized = Decimal::ZERO;
        let mut positions = Vec::new();
        for (key, position) in &self.positions {
            realized = add(realized, position.realized_pnl)?;
            if position.quantity.is_zero() {
                continue;
            }
            let mark = match self.mark_price_for(key)? {
                Some(price) => price,
                None => position.entry_price,
            };
            let is_perpetual = self
                .contracts
                .get(key)
                .is_some_and(ContractSpec::is_perpetual);
            let position_margin = if margin_mode && is_perpetual {
                let notional = abs(mul(mul(position.quantity, mark)?, position.multiplier)?)?;
                div(notional, self.config.leverage)?
            } else {
                Decimal::ZERO
            };
            positions.push(PositionView {
                symbol: self.symbol_for_key(key)?,
                quantity: position.quantity,
                entry_price: position.entry_price,
                unrealized_pnl: unrealized_pnl(position, mark)?,
                realized_pnl: position.realized_pnl,
                multiplier: position.multiplier,
                margin_used: position_margin,
                liquidation_price: self.liquidation_price_for(key)?,
            });
        }
        Ok(PortfolioView {
            cash: self.cash,
            equity,
            unrealized_pnl: unrealized,
            realized_pnl: realized,
            margin_used,
            available_margin: sub(equity, margin_used)?,
            positions,
            open_orders: self.working.len(),
        })
    }

    fn check_liquidation(&mut self, ts_ns: i128) -> Result<()> {
        if self.config.accounting != AccountingMode::Margin {
            return Ok(());
        }
        loop {
            let mut perp_positions: Vec<(String, Decimal, Decimal, Decimal, Decimal, Decimal)> =
                Vec::new();
            let mut total_maintenance = Decimal::ZERO;
            for (key, position) in &self.positions {
                if position.quantity.is_zero() {
                    continue;
                }
                let Some(spec) = self.contracts.get(key) else {
                    continue;
                };
                let Some(perpetual) = &spec.perpetual else {
                    continue;
                };
                let mark = match self.mark_price_for(key)? {
                    Some(price) => price,
                    None => position.entry_price,
                };
                let notional = abs(mul(mul(position.quantity, mark)?, position.multiplier)?)?;
                total_maintenance = add(
                    total_maintenance,
                    mul(notional, perpetual.maintenance_margin_rate)?,
                )?;
                perp_positions.push((
                    key.clone(),
                    position.quantity,
                    mark,
                    position.multiplier,
                    perpetual.maintenance_margin_rate,
                    perpetual.liquidation_fee_rate,
                ));
            }
            if perp_positions.is_empty() {
                break;
            }
            let (equity, _, _) = self.account_equity()?;
            if equity >= total_maintenance {
                break;
            }
            let deficit = sub(total_maintenance, equity)?;
            let mut closed_any = false;
            for (key, quantity, mark, multiplier, maintenance_rate, liquidation_fee_rate) in
                perp_positions
            {
                let position_abs = abs(quantity)?;
                if position_abs.is_zero() {
                    continue;
                }
                // Cancel all working orders for the liquidated symbol first.
                let working_ids: Vec<u64> = self
                    .working_by_symbol
                    .get(&key)
                    .map(|ids| ids.iter().copied().collect())
                    .unwrap_or_default();
                for order_id in working_ids {
                    if self.take_working(order_id).is_some() {
                        let report = self.report_mut(order_id)?;
                        report.status = OrderStatus::Canceled;
                        report.cancel_reason = Some(CancelReason::Liquidated);
                        report.completed_at_ns = Some(ts_ns);
                    }
                }
                // Partial liquidation: close the minimum quantity whose maintenance
                // relief `|dq| * mark * mult * (mmr - fee_rate)` covers the deficit.
                let relief_per_unit = mul(
                    mul(mark, multiplier)?,
                    sub(maintenance_rate, liquidation_fee_rate)?,
                )?;
                let mut close_quantity = position_abs;
                let mut partial = false;
                if relief_per_unit > Decimal::ZERO {
                    let required = div(deficit, relief_per_unit)?;
                    let rounded = match self.contracts.get(&key) {
                        Some(spec) if spec.precision.quantity.step > Decimal::ZERO => {
                            spec.precision.quantity.round_up(required)?
                        }
                        _ => required,
                    };
                    if rounded > Decimal::ZERO && rounded < position_abs {
                        close_quantity = rounded;
                        partial = true;
                    }
                }
                let side = if quantity > Decimal::ZERO {
                    OrderSide::Sell
                } else {
                    OrderSide::Buy
                };
                let fee = mul(
                    mul(mul(close_quantity, mark)?, multiplier)?,
                    liquidation_fee_rate,
                )?;
                let signed_close = if quantity > Decimal::ZERO {
                    neg(close_quantity)?
                } else {
                    close_quantity
                };
                let realized = match self.positions.get_mut(&key) {
                    Some(position) => {
                        apply_fill_to_position(position, signed_close, mark, multiplier)?
                    }
                    None => continue,
                };
                self.cash = sub(add(self.cash, realized)?, fee)?;
                let fill_id = self.next_fill_id;
                self.next_fill_id += 1;
                let reason = if partial {
                    format!(
                        "partial liquidation: account equity {equity} below maintenance margin {total_maintenance}; closed {close_quantity} of {position_abs}"
                    )
                } else {
                    format!(
                        "liquidation: account equity {equity} below maintenance margin {total_maintenance}"
                    )
                };
                self.fills.push(Fill {
                    fill_id,
                    kind: FillKind::Liquidation,
                    order_id: None,
                    pair_id: None,
                    symbol: self.symbol_for_key(&key)?,
                    ts_ns,
                    side: Some(side),
                    quantity: close_quantity,
                    price: mark,
                    fee,
                    realized_pnl: realized,
                    is_maker: false,
                    submitted_at_ns: None,
                    arrived_at_ns: None,
                    reason: Some(reason),
                });
                closed_any = true;
                // Recompute equity/maintenance after one liquidation action so a
                // partial close that restores health does not liquidate other symbols.
                break;
            }
            if !closed_any {
                break;
            }
        }
        Ok(())
    }

    fn record_equity_point(&mut self, ts_ns: i128) -> Result<()> {
        let (equity, unrealized, margin_used) = self.account_equity()?;
        self.equity_curve.push(EquityPoint {
            ts_ns,
            equity,
            cash: self.cash,
            unrealized_pnl: unrealized,
            margin_used,
        });
        Ok(())
    }

    // ------------------------------------------------------------------
    // Strategy actions -> orders
    // ------------------------------------------------------------------

    fn invoke_strategy(
        &mut self,
        envelope: &EventEnvelope,
        key: &str,
        symbol: &InstrumentId,
        ts_ns: i128,
        event_kind: MarketEventKind,
    ) -> Result<()> {
        let (candle, trade, book, funding_rate) = match self.markets.get(key) {
            Some(market) => (
                market.last_candle.clone(),
                market.last_trade.clone(),
                market.book_view.clone(),
                market.last_funding_rate,
            ),
            None => (None, None, None, None),
        };
        let mark_price = self.mark_price_for(key)?;
        let portfolio = self.portfolio_view()?;
        let result = {
            let market_view = MarketView {
                symbol,
                ts_ns,
                event_kind,
                candle: candle.as_ref(),
                trade: trade.as_ref(),
                book: book.as_ref(),
                funding_rate,
                mark_price,
            };
            self.strategy.on_event(envelope, &market_view, &portfolio)
        };
        self.strategy_invocations += 1;
        match result {
            Ok(actions) => self.handle_actions(actions, ts_ns),
            Err(message) => {
                let name = self.strategy.name().to_owned();
                self.warnings.push(format!(
                    "strategy {name} raised an error at {ts_ns} ns: {message}"
                ));
                Ok(())
            }
        }
    }

    fn handle_actions(&mut self, actions: Vec<StrategyAction>, ts_ns: i128) -> Result<()> {
        let mut requests: Vec<OrderRequest> = Vec::new();
        for action in actions {
            match action {
                StrategyAction::Order(request) => requests.push(request),
                StrategyAction::Target {
                    symbol,
                    target_quantity,
                } => {
                    let current = self
                        .positions
                        .get(&symbol.canonical())
                        .map_or(Decimal::ZERO, |position| position.quantity);
                    let delta = sub(target_quantity, current)?;
                    if abs(delta)? <= self.config.min_delta_quantity {
                        continue;
                    }
                    let side = if delta > Decimal::ZERO {
                        OrderSide::Buy
                    } else {
                        OrderSide::Sell
                    };
                    requests.push(OrderRequest::market(symbol, side, abs(delta)?));
                }
                StrategyAction::Cancel {
                    order_id,
                    client_order_id,
                    symbol,
                } => {
                    self.cancel_working_orders(
                        order_id,
                        client_order_id.as_deref(),
                        symbol.as_ref(),
                        ts_ns,
                    )?;
                }
            }
        }
        if requests.is_empty() {
            return Ok(());
        }

        let mut candidates: Vec<CandidateOrder> = Vec::new();
        for request in requests {
            let order_id = self.next_order_id;
            self.next_order_id += 1;
            let key = request.symbol.canonical();
            let Some(spec) = self.contracts.get(&key).cloned() else {
                self.reject_order(
                    order_id,
                    &request,
                    Decimal::ZERO,
                    None,
                    RejectReason::UnknownContract,
                    format!("no contract spec registered for symbol {key}"),
                    ts_ns,
                );
                continue;
            };
            if request.quantity <= Decimal::ZERO {
                self.reject_order(
                    order_id,
                    &request,
                    Decimal::ZERO,
                    None,
                    RejectReason::InvalidOrder,
                    "quantity must be positive".into(),
                    ts_ns,
                );
                continue;
            }
            if request.order_type == OrderType::Limit {
                match request.price {
                    Some(price) if price > Decimal::ZERO => {}
                    _ => {
                        self.reject_order(
                            order_id,
                            &request,
                            Decimal::ZERO,
                            None,
                            RejectReason::InvalidOrder,
                            "limit order requires a positive price".into(),
                            ts_ns,
                        );
                        continue;
                    }
                }
            }
            if let Some(stop) = request.stop_price {
                if stop <= Decimal::ZERO {
                    self.reject_order(
                        order_id,
                        &request,
                        Decimal::ZERO,
                        None,
                        RejectReason::InvalidOrder,
                        "stop order requires a positive stop price".into(),
                        ts_ns,
                    );
                    continue;
                }
                if request.time_in_force != TimeInForce::Gtc {
                    self.reject_order(
                        order_id,
                        &request,
                        Decimal::ZERO,
                        None,
                        RejectReason::InvalidOrder,
                        "stop orders support GTC time-in-force only".into(),
                        ts_ns,
                    );
                    continue;
                }
            }
            let rounded_qty = spec.precision.quantity.round_down(request.quantity)?;
            let limit_price = if request.order_type == OrderType::Limit {
                let raw = request.price.unwrap_or_default();
                let rounded = if request.side == OrderSide::Buy {
                    spec.precision.price.round_down(raw)?
                } else {
                    spec.precision.price.round_up(raw)?
                };
                if rounded <= Decimal::ZERO {
                    self.reject_order(
                        order_id,
                        &request,
                        rounded_qty,
                        Some(rounded),
                        RejectReason::InvalidOrder,
                        "limit price rounds to a non-positive value".into(),
                        ts_ns,
                    );
                    continue;
                }
                Some(rounded)
            } else {
                None
            };
            let stop_price = if let Some(raw) = request.stop_price {
                let rounded = spec.precision.price.round_half_up(raw)?;
                if rounded <= Decimal::ZERO {
                    self.reject_order(
                        order_id,
                        &request,
                        rounded_qty,
                        limit_price,
                        RejectReason::InvalidOrder,
                        "stop price rounds to a non-positive value".into(),
                        ts_ns,
                    );
                    continue;
                }
                Some(rounded)
            } else {
                None
            };
            if rounded_qty <= Decimal::ZERO {
                self.reject_order(
                    order_id,
                    &request,
                    rounded_qty,
                    limit_price,
                    RejectReason::QuantityRoundsToZero,
                    "quantity rounds to zero under the symbol's quantity precision step".into(),
                    ts_ns,
                );
                continue;
            }
            let reference_price = match limit_price {
                Some(price) => price,
                None => match self.mark_price_for(&key)? {
                    Some(mark) => {
                        if spec.precision.price.step > Decimal::ZERO {
                            spec.precision.price.round_half_up(mark)?
                        } else {
                            mark
                        }
                    }
                    None => {
                        self.reject_order(
                            order_id,
                            &request,
                            rounded_qty,
                            None,
                            RejectReason::InvalidOrder,
                            "no reference price available for market order".into(),
                            ts_ns,
                        );
                        continue;
                    }
                },
            };
            let notional_ok = spec
                .precision
                .validate_notional(Price::new(reference_price), Quantity::new(rounded_qty))?;
            if !notional_ok {
                let order_notional = mul(rounded_qty, reference_price)?;
                self.reject_order(
                    order_id,
                    &request,
                    rounded_qty,
                    limit_price,
                    RejectReason::MinNotional,
                    format!(
                        "order notional {order_notional} below min_notional {:?}",
                        spec.precision.min_notional
                    ),
                    ts_ns,
                );
                continue;
            }
            candidates.push(CandidateOrder {
                order_id,
                request,
                spec_key: key,
                rounded_qty,
                limit_price,
                stop_price,
                reference_price,
            });
        }

        if !candidates.is_empty() {
            if let Some((reason, detail)) = self.decision_risk_rejection(&candidates)? {
                for candidate in candidates {
                    self.reject_order(
                        candidate.order_id,
                        &candidate.request,
                        candidate.rounded_qty,
                        candidate.limit_price,
                        reason,
                        detail.clone(),
                        ts_ns,
                    );
                }
                return Ok(());
            }
        }

        for candidate in candidates {
            let spec = self
                .contracts
                .get(&candidate.spec_key)
                .cloned()
                .ok_or_else(|| BacktestError::MissingContract {
                    symbol: candidate.spec_key.clone(),
                })?;
            let position_quantity = self
                .positions
                .get(&candidate.spec_key)
                .map_or(Decimal::ZERO, |position| position.quantity);
            let mut effective_qty = candidate.rounded_qty;
            if candidate.request.reduce_only {
                let signed_delta = if candidate.request.side == OrderSide::Buy {
                    candidate.rounded_qty
                } else {
                    neg(candidate.rounded_qty)?
                };
                let same_direction = !position_quantity.is_zero()
                    && (position_quantity > Decimal::ZERO) == (signed_delta > Decimal::ZERO);
                if position_quantity.is_zero() || same_direction {
                    self.reject_order(
                        candidate.order_id,
                        &candidate.request,
                        candidate.rounded_qty,
                        candidate.limit_price,
                        RejectReason::ReduceOnly,
                        "reduce_only intent would open/increase a position (flat or same direction)"
                            .into(),
                        ts_ns,
                    );
                    continue;
                }
                let position_abs = abs(position_quantity)?;
                if abs(signed_delta)? > position_abs {
                    effective_qty = position_abs;
                }
            }
            if self.config.accounting == AccountingMode::Margin && spec.is_perpetual() {
                let signed_delta = if candidate.request.side == OrderSide::Buy {
                    effective_qty
                } else {
                    neg(effective_qty)?
                };
                let new_quantity = add(position_quantity, signed_delta)?;
                let additional = sub(abs(new_quantity)?, abs(position_quantity)?)?;
                if additional > Decimal::ZERO {
                    let multiplier = contract_multiplier(&spec);
                    let required = div(
                        mul(mul(additional, candidate.reference_price)?, multiplier)?,
                        self.config.leverage,
                    )?;
                    let (equity, _, margin_used) = self.account_equity()?;
                    let available = sub(equity, margin_used)?;
                    if required > available {
                        self.reject_order(
                            candidate.order_id,
                            &candidate.request,
                            candidate.rounded_qty,
                            candidate.limit_price,
                            RejectReason::InsufficientMargin,
                            format!(
                                "required initial margin {required} exceeds available margin {available}"
                            ),
                            ts_ns,
                        );
                        continue;
                    }
                }
            }
            let latency_ms = self.config.latency_ms_for(&candidate.request.symbol);
            let latency_ns = i128::from(latency_ms)
                .checked_mul(NS_PER_MS)
                .ok_or_else(|| BacktestError::Arithmetic("latency ns overflow".into()))?;
            let arrived_at_ns = ts_ns
                .checked_add(latency_ns)
                .ok_or_else(|| BacktestError::Arithmetic("arrival timestamp overflow".into()))?;
            let client_order_id = candidate
                .request
                .client_order_id
                .clone()
                .unwrap_or_else(|| format!("bt-{}", candidate.order_id));
            let report = OrderReport {
                order_id: candidate.order_id,
                client_order_id,
                pair_id: candidate.request.pair_id.clone(),
                symbol: candidate.request.symbol.clone(),
                side: candidate.request.side,
                order_type: candidate.request.order_type,
                time_in_force: candidate.request.time_in_force,
                reduce_only: candidate.request.reduce_only,
                requested_quantity: candidate.request.quantity,
                rounded_quantity: candidate.rounded_qty,
                limit_price: candidate.limit_price,
                stop_price: candidate.stop_price,
                status: OrderStatus::New,
                filled_quantity: Decimal::ZERO,
                average_fill_price: None,
                reject_reason: None,
                reject_detail: None,
                cancel_reason: None,
                submitted_at_ns: ts_ns,
                arrived_at_ns: Some(arrived_at_ns),
                completed_at_ns: None,
                fill_count: 0,
            };
            self.push_report(report);
            let working = WorkingOrder {
                order_id: candidate.order_id,
                symbol: candidate.request.symbol.clone(),
                side: candidate.request.side,
                order_type: candidate.request.order_type,
                time_in_force: candidate.request.time_in_force,
                pair_id: candidate.request.pair_id.clone(),
                limit_price: candidate.limit_price,
                stop_price: candidate.stop_price,
                remaining_qty: effective_qty,
                filled_qty: Decimal::ZERO,
                notional_filled: Decimal::ZERO,
                submitted_at_ns: ts_ns,
                arrived_at_ns,
                expire_at_ns: None,
                queue_ahead: Decimal::ZERO,
                arrived: false,
            };
            self.insert_working(working);
        }
        Ok(())
    }

    /// Cancel working orders matching all provided filters (all `None` cancels every
    /// working order, including not-yet-arrived and pending-stop orders).
    fn cancel_working_orders(
        &mut self,
        order_id: Option<u64>,
        client_order_id: Option<&str>,
        symbol: Option<&InstrumentId>,
        ts_ns: i128,
    ) -> Result<()> {
        let matching: Vec<u64> = self
            .working
            .keys()
            .copied()
            .filter(|id| {
                if order_id.is_some_and(|target| target != *id) {
                    return false;
                }
                if let Some(sym) = symbol {
                    if self
                        .working
                        .get(id)
                        .is_none_or(|order| order.symbol.canonical() != sym.canonical())
                    {
                        return false;
                    }
                }
                if let Some(cid) = client_order_id {
                    let matches = self
                        .order_index
                        .get(id)
                        .and_then(|index| self.orders.get(*index))
                        .is_some_and(|report| report.client_order_id == cid);
                    if !matches {
                        return false;
                    }
                }
                true
            })
            .collect();
        for id in matching {
            let Some(order) = self.take_working(id) else {
                continue;
            };
            debug!(
                order_id = id,
                symbol = %order.symbol.canonical(),
                "order canceled by strategy"
            );
            let report = self.report_mut(id)?;
            report.status = OrderStatus::Canceled;
            report.cancel_reason = Some(CancelReason::StrategyCancel);
            report.completed_at_ns = Some(ts_ns);
        }
        Ok(())
    }

    fn decision_risk_rejection(
        &self,
        candidates: &[CandidateOrder],
    ) -> Result<Option<(RejectReason, String)>> {
        let limits = &self.config.risk_limits;
        if limits.trading_halted {
            return Ok(Some((
                RejectReason::TradingHalted,
                "trading_halted: kill switch enabled; order rejected".into(),
            )));
        }
        if let Some(loss_limit) = limits.daily_loss_limit {
            let (_, unrealized, _) = self.account_equity()?;
            let mut realized = Decimal::ZERO;
            for position in self.positions.values() {
                realized = add(realized, position.realized_pnl)?;
            }
            let combined = add(realized, unrealized)?;
            if combined <= neg(loss_limit)? {
                return Ok(Some((
                    RejectReason::DailyLossLimit,
                    format!("cumulative pnl {combined} reached daily loss limit -{loss_limit}"),
                )));
            }
        }
        if candidates.len() > limits.max_orders_per_decision {
            return Ok(Some((
                RejectReason::MaxOrdersPerDecision,
                format!(
                    "decision contains {} orders, exceeding max_orders_per_decision {}",
                    candidates.len(),
                    limits.max_orders_per_decision
                ),
            )));
        }
        if let Some(limit) = limits.max_order_notional {
            for candidate in candidates {
                let notional = mul(abs(candidate.rounded_qty)?, candidate.reference_price)?;
                if notional > limit {
                    return Ok(Some((
                        RejectReason::MaxOrderNotional,
                        format!(
                            "{} order notional {notional} exceeds max_order_notional {limit}",
                            candidate.spec_key
                        ),
                    )));
                }
            }
        }
        if let Some(limit) = limits.max_total_notional_per_decision {
            let mut total = Decimal::ZERO;
            for candidate in candidates {
                total = add(
                    total,
                    mul(abs(candidate.rounded_qty)?, candidate.reference_price)?,
                )?;
            }
            if total > limit {
                return Ok(Some((
                    RejectReason::MaxTotalNotional,
                    format!(
                        "decision total notional {total} exceeds max_total_notional_per_decision {limit}"
                    ),
                )));
            }
        }
        Ok(None)
    }

    // ------------------------------------------------------------------
    // Reports
    // ------------------------------------------------------------------

    fn push_report(&mut self, report: OrderReport) {
        let index = self.orders.len();
        self.order_index.insert(report.order_id, index);
        self.orders.push(report);
    }

    fn report_mut(&mut self, order_id: u64) -> Result<&mut OrderReport> {
        let index =
            self.order_index.get(&order_id).copied().ok_or_else(|| {
                BacktestError::Arithmetic(format!("missing order report {order_id}"))
            })?;
        Ok(&mut self.orders[index])
    }

    #[allow(clippy::too_many_arguments)]
    fn reject_order(
        &mut self,
        order_id: u64,
        request: &OrderRequest,
        rounded_qty: Decimal,
        limit_price: Option<Decimal>,
        reason: RejectReason,
        detail: String,
        ts_ns: i128,
    ) {
        let client_order_id = request
            .client_order_id
            .clone()
            .unwrap_or_else(|| format!("bt-{order_id}"));
        let report = OrderReport {
            order_id,
            client_order_id,
            pair_id: request.pair_id.clone(),
            symbol: request.symbol.clone(),
            side: request.side,
            order_type: request.order_type,
            time_in_force: request.time_in_force,
            reduce_only: request.reduce_only,
            requested_quantity: request.quantity,
            rounded_quantity: rounded_qty,
            limit_price,
            stop_price: request.stop_price,
            status: OrderStatus::Rejected,
            filled_quantity: Decimal::ZERO,
            average_fill_price: None,
            reject_reason: Some(reason),
            reject_detail: Some(detail.clone()),
            cancel_reason: None,
            submitted_at_ns: ts_ns,
            arrived_at_ns: None,
            completed_at_ns: Some(ts_ns),
            fill_count: 0,
        };
        debug!(order_id, reason = reason.as_str(), detail = %detail, "order rejected");
        self.push_report(report);
    }

    fn mark_order_rejected(
        &mut self,
        order: &WorkingOrder,
        reason: RejectReason,
        detail: String,
        ts_ns: i128,
    ) -> Result<()> {
        let report = self.report_mut(order.order_id)?;
        report.status = OrderStatus::Rejected;
        report.reject_reason = Some(reason);
        report.reject_detail = Some(detail);
        report.completed_at_ns = Some(ts_ns);
        report.cancel_reason = None;
        Ok(())
    }
}

// ----------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------

fn contract_multiplier(spec: &ContractSpec) -> Decimal {
    spec.perpetual
        .as_ref()
        .map_or(Decimal::ONE, |perpetual| perpetual.contract_multiplier)
}

fn validate_candle(candle: &Candle) -> Result<()> {
    let open = candle.open.value();
    let high = candle.high.value();
    let low = candle.low.value();
    let close = candle.close.value();
    let volume = candle.volume.value();
    if open <= Decimal::ZERO
        || high <= Decimal::ZERO
        || low <= Decimal::ZERO
        || close <= Decimal::ZERO
    {
        return Err(BacktestError::Event(QuantError::InvalidEvent(
            "candle prices must be positive".into(),
        )));
    }
    if high < low || high < open || high < close || low > open || low > close {
        return Err(BacktestError::Event(QuantError::InvalidEvent(
            "candle OHLC bounds are inconsistent".into(),
        )));
    }
    if volume < Decimal::ZERO {
        return Err(BacktestError::Event(QuantError::InvalidEvent(
            "candle volume must be non-negative".into(),
        )));
    }
    Ok(())
}

pub(crate) fn canonical_event_ts(
    payload: &MarketEvent,
    envelope_timestamps: &quant_core::EventTimestamps,
    offset_ns: i128,
) -> Result<i128> {
    let base_ns = match payload {
        MarketEvent::Candle(candle) => candle.close_time.epoch_ns(),
        MarketEvent::Gap(gap) => gap.detected_at.epoch_ns(),
        _ => {
            let stamps = payload.timestamps().unwrap_or(envelope_timestamps);
            stamps
                .exchange_ts_ns
                .map_or_else(|| stamps.receive_ts_ns.epoch_ns(), |ts| ts.epoch_ns())
        }
    };
    base_ns
        .checked_add(offset_ns)
        .ok_or_else(|| BacktestError::Arithmetic("canonical timestamp overflow".into()))
}

fn floor_ms(ts_ns: i128) -> i128 {
    ts_ns.div_euclid(NS_PER_MS)
}

fn settlement_boundaries_crossed(
    previous_ms: Option<i128>,
    now_ms: i128,
    interval_ms: i128,
) -> Result<Vec<i128>> {
    let Some(previous_ms) = previous_ms else {
        return Ok(Vec::new());
    };
    if interval_ms <= 0 || now_ms <= previous_ms {
        return Ok(Vec::new());
    }
    let mut boundary = (previous_ms.div_euclid(interval_ms) + 1) * interval_ms;
    let mut boundaries = Vec::new();
    while boundary <= now_ms {
        boundaries.push(boundary);
        if boundaries.len() > MAX_FUNDING_BOUNDARIES_PER_STEP {
            return Err(BacktestError::Arithmetic(
                "too many funding boundaries crossed in one step".into(),
            ));
        }
        boundary += interval_ms;
    }
    Ok(boundaries)
}

fn rate_at_or_before(history: &[(i128, Decimal)], at_ms: i128, assumed: Decimal) -> Decimal {
    let mut candidate: Option<Decimal> = None;
    for (timestamp_ms, rate) in history {
        if *timestamp_ms <= at_ms {
            candidate = Some(*rate);
        } else {
            break;
        }
    }
    candidate.unwrap_or(assumed)
}

fn apply_slippage(side: OrderSide, reference_price: Decimal, bps: Decimal) -> Result<Decimal> {
    let adjustment = bps_of(reference_price, bps)?;
    match side {
        OrderSide::Buy => add(reference_price, adjustment),
        OrderSide::Sell => sub(reference_price, adjustment),
    }
}

fn book_level_qty(book: &L2OrderBook, side: OrderSide, price: Decimal) -> Decimal {
    let levels = match side {
        OrderSide::Buy => book.top_bids(usize::MAX),
        OrderSide::Sell => book.top_asks(usize::MAX),
    };
    levels
        .into_iter()
        .find(|level| level.price.value() == price)
        .map_or(Decimal::ZERO, |level| level.quantity.value())
}

fn unrealized_pnl(position: &PositionState, mark: Decimal) -> Result<Decimal> {
    mul(
        mul(sub(mark, position.entry_price)?, position.quantity)?,
        position.multiplier,
    )
}

/// Apply a fill of `signed_delta` (positive = bought, negative = sold) at
/// `fill_price` to `position`, returning the realized PnL released (zero for opens and
/// same-direction adds). Mirrors the Python baseline's `_apply_fill_to_position`.
fn apply_fill_to_position(
    position: &mut PositionState,
    signed_delta: Decimal,
    fill_price: Decimal,
    multiplier: Decimal,
) -> Result<Decimal> {
    if signed_delta.is_zero() {
        return Ok(Decimal::ZERO);
    }
    if position.quantity.is_zero()
        || (position.quantity > Decimal::ZERO) == (signed_delta > Decimal::ZERO)
    {
        let new_quantity = add(position.quantity, signed_delta)?;
        if position.quantity.is_zero() {
            position.entry_price = fill_price;
        } else {
            let existing = mul(position.entry_price, position.quantity)?;
            let delta_notional = mul(fill_price, signed_delta)?;
            position.entry_price = div(add(existing, delta_notional)?, new_quantity)?;
        }
        position.quantity = new_quantity;
        return Ok(Decimal::ZERO);
    }
    let direction = if position.quantity > Decimal::ZERO {
        Decimal::ONE
    } else {
        neg(Decimal::ONE)?
    };
    let position_abs = abs(position.quantity)?;
    let delta_abs = abs(signed_delta)?;
    let reduce_quantity = std::cmp::min(delta_abs, position_abs);
    let realized = mul(
        mul(
            mul(reduce_quantity, direction)?,
            sub(fill_price, position.entry_price)?,
        )?,
        multiplier,
    )?;
    position.realized_pnl = add(position.realized_pnl, realized)?;
    if delta_abs > position_abs {
        let remaining = sub(delta_abs, position_abs)?;
        let new_direction = if signed_delta > Decimal::ZERO {
            Decimal::ONE
        } else {
            neg(Decimal::ONE)?
        };
        position.quantity = mul(remaining, new_direction)?;
        position.entry_price = fill_price;
    } else {
        position.quantity = add(position.quantity, signed_delta)?;
        if position.quantity.is_zero() {
            position.entry_price = Decimal::ZERO;
        }
    }
    Ok(realized)
}

// ----------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BacktestConfig;
    use crate::strategy::ScriptedTargetStrategy;
    use quant_core::{
        decimal_from_str, EventTimestamps, FundingSchedule, MarketType, PerpetualDetails,
        PrecisionRule, PrecisionSpec, RiskParamSource, TimestampNs, VenueId,
    };
    use quant_events::Candle;

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid decimal")
    }

    fn spot_symbol() -> InstrumentId {
        InstrumentId::new(
            VenueId::new("binance").expect("venue"),
            "BTC",
            "USDT",
            MarketType::Spot,
            "BTCUSDT",
        )
        .expect("symbol")
    }

    fn perp_symbol() -> InstrumentId {
        InstrumentId::new(
            VenueId::new("binance").expect("venue"),
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            "BTCUSDT",
        )
        .expect("symbol")
    }

    fn spot_contract() -> ContractSpec {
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

    fn perp_contract(multiplier: &str) -> ContractSpec {
        ContractSpec::new(
            perp_symbol(),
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

    use quant_core::MarginMode;

    /// 8h-aligned UTC base used by unit tests (a multiple of 28_800_000 ms).
    const BASE_MS: i64 = 1_728_000_000_000;

    fn stamps(ts_ns: i128) -> EventTimestamps {
        EventTimestamps::new(
            Some(TimestampNs::from_epoch_ns(ts_ns)),
            TimestampNs::from_epoch_ns(ts_ns),
            TimestampNs::from_epoch_ns(ts_ns),
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn candle_event(
        symbol: &InstrumentId,
        sequence: u64,
        open_ms: i64,
        close_ms: i64,
        open: &str,
        high: &str,
        low: &str,
        close: &str,
        volume: &str,
    ) -> EventEnvelope {
        let open_ns = i128::from(open_ms + BASE_MS) * NS_PER_MS;
        let close_ns = i128::from(close_ms + BASE_MS) * NS_PER_MS;
        let candle = Candle {
            symbol: symbol.clone(),
            open_time: TimestampNs::from_epoch_ns(open_ns),
            close_time: TimestampNs::from_epoch_ns(close_ns),
            interval: "1h".into(),
            open: Price::new(dec(open)),
            high: Price::new(dec(high)),
            low: Price::new(dec(low)),
            close: Price::new(dec(close)),
            volume: Quantity::new(dec(volume)),
            quote_volume: None,
            trade_count: None,
            is_closed: true,
        };
        EventEnvelope::new(sequence, stamps(open_ns), MarketEvent::Candle(candle))
            .expect("envelope")
    }

    #[test]
    fn apply_fill_handles_open_add_reduce_and_flip() {
        let mut position = PositionState::new(dec("1"));
        assert_eq!(
            apply_fill_to_position(&mut position, dec("2"), dec("100"), dec("1")).unwrap(),
            Decimal::ZERO
        );
        assert_eq!(position.quantity, dec("2"));
        assert_eq!(position.entry_price, dec("100"));
        assert_eq!(
            apply_fill_to_position(&mut position, dec("2"), dec("120"), dec("1")).unwrap(),
            Decimal::ZERO
        );
        assert_eq!(position.quantity, dec("4"));
        assert_eq!(position.entry_price, dec("110"));
        let realized =
            apply_fill_to_position(&mut position, dec("-1"), dec("130"), dec("1")).unwrap();
        assert_eq!(realized, dec("20"));
        assert_eq!(position.quantity, dec("3"));
        assert_eq!(position.entry_price, dec("110"));
        let realized =
            apply_fill_to_position(&mut position, dec("-5"), dec("90"), dec("1")).unwrap();
        assert_eq!(realized, dec("-60"));
        assert_eq!(position.quantity, dec("-2"));
        assert_eq!(position.entry_price, dec("90"));
    }

    #[test]
    fn funding_boundaries_are_utc_aligned() {
        let interval = 8 * 3_600_000;
        assert_eq!(
            settlement_boundaries_crossed(Some(0), 8 * 3_600_000, interval).unwrap(),
            vec![28_800_000]
        );
        assert_eq!(
            settlement_boundaries_crossed(Some(28_800_000), 28_800_000, interval).unwrap(),
            Vec::<i128>::new()
        );
        assert_eq!(
            settlement_boundaries_crossed(None, 100_000_000, interval).unwrap(),
            Vec::<i128>::new()
        );
    }

    #[test]
    fn spot_market_round_trip_matches_expected_cash() {
        let config = BacktestConfig {
            fee_schedule: crate::config::FeeSchedule {
                maker_fee_rate: dec("0.0002"),
                taker_fee_rate: dec("0.0005"),
            },
            ..BacktestConfig::default()
        };
        let targets = BTreeMap::from([(0usize, dec("1")), (1usize, dec("0"))]);
        let strategy = Box::new(ScriptedTargetStrategy::new(targets));
        let engine = BacktestEngine::new(config, vec![spot_contract()], strategy).expect("engine");
        let symbol = spot_symbol();
        let events = vec![
            candle_event(&symbol, 1, 0, 3_600_000, "100", "101", "99", "100", "1000"),
            candle_event(
                &symbol, 2, 3_600_000, 7_200_000, "110", "111", "109", "110", "1000",
            ),
        ];
        let result = engine.run(events).expect("run");
        assert_eq!(result.orders.len(), 2);
        assert_eq!(result.orders[0].status, OrderStatus::Filled);
        assert_eq!(result.orders[1].status, OrderStatus::Filled);
        assert_eq!(result.fills.len(), 2);
        assert_eq!(result.fills[0].price, dec("100.05"));
        assert_eq!(result.fills[0].fee, dec("0.050025"));
        assert_eq!(result.fills[1].price, dec("109.945"));
        assert_eq!(result.fills[1].realized_pnl, dec("9.895"));
        assert_eq!(result.equity_curve.len(), 2);
    }

    #[test]
    fn perpetual_funding_charges_long_position() {
        let config = BacktestConfig {
            assumed_funding_rate: dec("0.0001"),
            fee_schedule: crate::config::FeeSchedule {
                maker_fee_rate: Decimal::ZERO,
                taker_fee_rate: Decimal::ZERO,
            },
            slippage: crate::config::SlippageConfig {
                fallback_slippage_bps: Decimal::ZERO,
            },
            ..BacktestConfig::default()
        };
        let targets = BTreeMap::from([(0usize, dec("1"))]);
        let strategy = Box::new(ScriptedTargetStrategy::new(targets));
        let engine =
            BacktestEngine::new(config, vec![perp_contract("1")], strategy).expect("engine");
        let symbol = perp_symbol();
        // First bar at 07:00 establishes the funding baseline; second bar at 09:00
        // crosses the 08:00 UTC boundary.
        let events = vec![
            candle_event(
                &symbol,
                1,
                7 * 3_600_000,
                7 * 3_600_000 + 3_600_000 - 1,
                "100",
                "100",
                "100",
                "100",
                "10",
            ),
            candle_event(
                &symbol,
                2,
                9 * 3_600_000,
                9 * 3_600_000 + 3_600_000 - 1,
                "100",
                "100",
                "100",
                "100",
                "10",
            ),
        ];
        let result = engine.run(events).expect("run");
        let funding: Vec<&Fill> = result
            .fills
            .iter()
            .filter(|fill| fill.kind == FillKind::Funding)
            .collect();
        assert_eq!(funding.len(), 1);
        assert_eq!(funding[0].realized_pnl, dec("-0.01"));
        assert_eq!(
            funding[0].ts_ns,
            i128::from(BASE_MS + 8 * 3_600_000) * NS_PER_MS
        );
    }

    #[test]
    fn out_of_order_event_is_rejected() {
        let mut engine =
            BacktestEngine::with_default_strategy(BacktestConfig::default(), vec![spot_contract()])
                .expect("engine");
        let symbol = spot_symbol();
        let first = candle_event(&symbol, 1, 0, 3_600_000, "100", "101", "99", "100", "10");
        let second = candle_event(&symbol, 2, 0, 1_800_000, "100", "101", "99", "100", "10");
        engine.process_event(first).expect("first");
        let error = engine.process_event(second).expect_err("must reject");
        assert!(matches!(error, BacktestError::OutOfOrderTimestamp { .. }));
    }

    #[test]
    fn replay_hash_is_stable() {
        let build = || {
            let targets = BTreeMap::from([(0usize, dec("1")), (1usize, dec("0"))]);
            let engine = BacktestEngine::new(
                BacktestConfig::default(),
                vec![spot_contract()],
                Box::new(ScriptedTargetStrategy::new(targets)),
            )
            .expect("engine");
            let symbol = spot_symbol();
            engine
                .run(vec![
                    candle_event(&symbol, 1, 0, 3_600_000, "100", "101", "99", "100", "1000"),
                    candle_event(
                        &symbol, 2, 3_600_000, 7_200_000, "110", "111", "109", "110", "1000",
                    ),
                ])
                .expect("run")
        };
        let first = build();
        let second = build();
        assert_eq!(first.replay_hash, second.replay_hash);
        assert_eq!(first.replay_hash.len(), 32);
    }
}
