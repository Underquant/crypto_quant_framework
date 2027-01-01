//! Strategy contract, market/portfolio views and deterministic scripted strategies.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use quant_core::InstrumentId;
use quant_events::{Candle, EventEnvelope, TradeTick};

use crate::types::{OrderRequest, StrategyAction};

/// Which kind of market event triggered a strategy decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketEventKind {
    /// OHLCV candle (bar closed).
    Candle,
    /// Trade print.
    Trade,
    /// Order book snapshot.
    BookSnapshot,
    /// Order book incremental update.
    BookDelta,
    /// Funding rate event.
    Funding,
    /// Open interest event.
    OpenInterest,
    /// Liquidation event.
    Liquidation,
    /// Instrument metadata event.
    InstrumentMetadata,
    /// Connection state event.
    ConnectionState,
    /// Gap event.
    Gap,
}

/// Top-of-book view passed to a strategy when a snapshot/delta has been applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookView {
    /// Whether the book is usable (not invalidated by a gap, valid sequence policy,
    /// two-sided).
    pub usable: bool,
    /// Best-first bid levels (price, quantity).
    pub bids: Vec<(Decimal, Decimal)>,
    /// Best-first ask levels (price, quantity).
    pub asks: Vec<(Decimal, Decimal)>,
}

impl BookView {
    /// Best bid price.
    #[must_use]
    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids.first().map(|(price, _)| *price)
    }

    /// Best ask price.
    #[must_use]
    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks.first().map(|(price, _)| *price)
    }

    /// Mid price when both sides exist and the book is usable.
    #[must_use]
    pub fn mid_price(&self) -> Option<Decimal> {
        if !self.usable {
            return None;
        }
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        bid.checked_add(ask)?.checked_div(Decimal::TWO)
    }

    /// Spread when both sides exist and the book is usable.
    #[must_use]
    pub fn spread(&self) -> Option<Decimal> {
        if !self.usable {
            return None;
        }
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        ask.checked_sub(bid)
    }
}

/// Current market context for the symbol whose event is being processed.
#[derive(Clone, Debug)]
pub struct MarketView<'a> {
    /// Symbol of the event.
    pub symbol: &'a InstrumentId,
    /// Canonical event timestamp (nanoseconds).
    pub ts_ns: i128,
    /// Event kind.
    pub event_kind: MarketEventKind,
    /// Latest candle for this symbol, if any (updated on `Candle` events).
    pub candle: Option<&'a Candle>,
    /// Latest trade tick for this symbol, if any (updated on `Trade` events).
    pub trade: Option<&'a TradeTick>,
    /// Latest order book view, if any book event has been seen.
    pub book: Option<&'a BookView>,
    /// Latest funding rate for this symbol, if any.
    pub funding_rate: Option<Decimal>,
    /// Latest known mark price for this symbol (trade price, else candle close, else
    /// usable book mid).
    pub mark_price: Option<Decimal>,
}

/// Position view passed to a strategy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionView {
    /// Instrument.
    pub symbol: InstrumentId,
    /// Signed quantity.
    pub quantity: Decimal,
    /// Weighted-average entry price.
    pub entry_price: Decimal,
    /// Unrealized PnL at the current mark price.
    pub unrealized_pnl: Decimal,
    /// Realized PnL accumulated on the position (including funding).
    pub realized_pnl: Decimal,
    /// Contract multiplier.
    pub multiplier: Decimal,
    /// Initial margin currently allocated to this position (`0` in cash mode).
    pub margin_used: Decimal,
    /// Estimated cross-margin liquidation price for a perpetual position in
    /// [`crate::AccountingMode::Margin`] (using the contract's maintenance-margin
    /// rate and the rest of the account marked at current prices); `None` for spot,
    /// cash mode, flat positions or non-positive estimates.
    pub liquidation_price: Option<Decimal>,
}

/// Account state visible to a strategy at decision time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortfolioView {
    /// Wallet/cash balance.
    pub cash: Decimal,
    /// Mark-to-market equity.
    pub equity: Decimal,
    /// Unrealized PnL summed across positions.
    pub unrealized_pnl: Decimal,
    /// Realized PnL summed across positions (including funding).
    pub realized_pnl: Decimal,
    /// Initial margin currently used (`0` in cash mode).
    pub margin_used: Decimal,
    /// Equity minus initial margin used.
    pub available_margin: Decimal,
    /// Open positions (non-zero quantity), sorted by canonical symbol.
    pub positions: Vec<PositionView>,
    /// Number of currently working orders (submitted but not terminal).
    pub open_orders: usize,
}

/// Strategy interface: market context + portfolio state in, actions out.
///
/// The engine invokes `on_market` once per symbol-bearing market event (after the
/// engine has applied the event to its market state, settled funding and matched
/// resting orders). A returned `Err(String)` is recorded as a warning and treated as
/// an empty action list — matching the Python baseline's "strategy exception does
/// not abort the run" rule — rather than aborting the backtest.
pub trait Strategy {
    /// Produce zero or more actions for this market event.
    fn on_market(
        &mut self,
        market: &MarketView<'_>,
        portfolio: &PortfolioView,
    ) -> std::result::Result<Vec<StrategyAction>, String>;

    /// Raw-event hook invoked once per symbol-bearing event with both the original
    /// [`EventEnvelope`] and the derived [`MarketView`]. Defaults to [`Self::on_market`],
    /// so existing strategies only need to implement `on_market`; strategies that feed
    /// the P5 `quant-features` engine (or any other envelope-driven component) can
    /// override this instead.
    fn on_event(
        &mut self,
        _envelope: &EventEnvelope,
        market: &MarketView<'_>,
        portfolio: &PortfolioView,
    ) -> std::result::Result<Vec<StrategyAction>, String> {
        self.on_market(market, portfolio)
    }

    /// Stable strategy name used in logs/diagnostics.
    fn name(&self) -> &str {
        "strategy"
    }
}

/// Deterministic fixture strategy: at 0-based invocation index `k`, request the
/// configured target quantity for the symbol of the current event.
///
/// Missing indices return no actions (equivalent to Python `_ScriptedStrategy`
/// re-requesting the current position, which yields a zero delta).
#[derive(Clone, Debug, Default)]
pub struct ScriptedTargetStrategy {
    targets: BTreeMap<usize, Decimal>,
    index: usize,
}

impl ScriptedTargetStrategy {
    /// Build from a map of invocation index -> target signed quantity.
    #[must_use]
    pub fn new(targets: BTreeMap<usize, Decimal>) -> Self {
        Self { targets, index: 0 }
    }

    /// Number of strategy invocations so far.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }
}

impl Strategy for ScriptedTargetStrategy {
    fn on_market(
        &mut self,
        market: &MarketView<'_>,
        _portfolio: &PortfolioView,
    ) -> std::result::Result<Vec<StrategyAction>, String> {
        let current = self.index;
        self.index += 1;
        match self.targets.get(&current) {
            Some(target) => Ok(vec![StrategyAction::Target {
                symbol: market.symbol.clone(),
                target_quantity: *target,
            }]),
            None => Ok(Vec::new()),
        }
    }

    fn name(&self) -> &str {
        "scripted_targets"
    }
}

/// Deterministic fixture strategy: emit a fixed list of order requests at specific
/// 0-based invocation indices.
#[derive(Clone, Debug, Default)]
pub struct ScriptedOrderStrategy {
    orders: BTreeMap<usize, Vec<OrderRequest>>,
    index: usize,
}

impl ScriptedOrderStrategy {
    /// Build from a map of invocation index -> order requests.
    #[must_use]
    pub fn new(orders: BTreeMap<usize, Vec<OrderRequest>>) -> Self {
        Self { orders, index: 0 }
    }

    /// Number of strategy invocations so far.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }
}

impl Strategy for ScriptedOrderStrategy {
    fn on_market(
        &mut self,
        _market: &MarketView<'_>,
        _portfolio: &PortfolioView,
    ) -> std::result::Result<Vec<StrategyAction>, String> {
        let current = self.index;
        self.index += 1;
        Ok(self
            .orders
            .get(&current)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(StrategyAction::Order)
            .collect())
    }

    fn name(&self) -> &str {
        "scripted_orders"
    }
}

/// Serializable strategy specification used by JSON scenarios / fixtures.
///
/// Map keys are JSON object keys (invocation index as a decimal string, e.g. `"0"`),
/// because JSON object keys must be strings; for example
/// `{"kind":"scripted_targets","targets":{"0":"1","1":"0"}}`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StrategySpec {
    /// Target-position script (see [`ScriptedTargetStrategy`]).
    ScriptedTargets {
        /// Invocation index (decimal string) -> signed target quantity.
        #[serde(default)]
        targets: BTreeMap<String, Decimal>,
    },
    /// Explicit order-request script (see [`ScriptedOrderStrategy`]).
    ScriptedOrders {
        /// Invocation index (decimal string) -> order requests.
        #[serde(default)]
        orders: BTreeMap<String, Vec<OrderRequest>>,
    },
    /// Feature-driven momentum/target strategy backed by `quant-features`
    /// (available with the default `features` feature). On each completed feature
    /// bar for the current symbol, a signal above `threshold` targets `+quantity`,
    /// below `-threshold` targets `-quantity`, and neutral signals keep the last
    /// target. See [`crate::feature_strategy::FeatureMomentumStrategy`].
    #[cfg(feature = "features")]
    FeatureMomentum {
        /// Feature bar interval (`"100ms"` .. `"15m"`, e.g. `"1s"` or `"1m"`).
        #[serde(default = "default_feature_interval")]
        interval: String,
        /// Signal extracted from each completed feature bar.
        #[serde(default)]
        signal: crate::feature_strategy::FeatureSignal,
        /// Absolute signal threshold (strictly greater/less triggers a target).
        threshold: Decimal,
        /// Absolute target quantity when the signal triggers.
        quantity: Decimal,
    },
    /// Strategy that never trades.
    #[default]
    Noop,
}

#[cfg(feature = "features")]
fn default_feature_interval() -> String {
    "1m".to_owned()
}

impl StrategySpec {
    /// Build a boxed runtime strategy, validating invocation-index keys.
    pub fn build(&self) -> crate::error::Result<Box<dyn Strategy>> {
        match self {
            Self::ScriptedTargets { targets } => {
                let mut map = BTreeMap::new();
                for (key, value) in targets {
                    let index = parse_invocation_index(key)?;
                    map.insert(index, *value);
                }
                Ok(Box::new(ScriptedTargetStrategy::new(map)))
            }
            Self::ScriptedOrders { orders } => {
                let mut map = BTreeMap::new();
                for (key, value) in orders {
                    let index = parse_invocation_index(key)?;
                    map.insert(index, value.clone());
                }
                Ok(Box::new(ScriptedOrderStrategy::new(map)))
            }
            #[cfg(feature = "features")]
            Self::FeatureMomentum {
                interval,
                signal,
                threshold,
                quantity,
            } => Ok(Box::new(
                crate::feature_strategy::FeatureMomentumStrategy::new(
                    interval, *signal, *threshold, *quantity,
                )?,
            )),
            Self::Noop => Ok(Box::new(ScriptedTargetStrategy::default())),
        }
    }
}

fn parse_invocation_index(key: &str) -> crate::error::Result<usize> {
    key.trim().parse::<usize>().map_err(|error| {
        crate::error::BacktestError::InvalidScenario(format!(
            "invalid strategy invocation index {key:?}: {error}"
        ))
    })
}
