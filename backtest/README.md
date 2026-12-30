# backtest/ — Historical Backtest Engine

This package replays historical candles through a `strategy.interfaces.Strategy`
implementation using the **same** strategy/risk contracts live and paper trading use
(`strategy.interfaces.MarketSnapshot`/`PortfolioSnapshot`/`TargetPosition`/`OrderIntent`,
`risk.dashboard_risk_gate.DashboardRiskGate`), and simulates fills against a configurable
cost model instead of talking to any real or mock exchange adapter. It is the delivery
for the original plan's "测试与验收" requirement that **the same strategy can run in
backtest and paper trading** — before this package, every concrete strategy in
`strategy/` could only be exercised against `exchange_interface.mock_adapter`, with no
historical replay, no cost accounting, and no return/drawdown statistics at all.

Read this together with the root `DELIVERY_NOTES.md` and `execution/README.md` (same
project, same honesty conventions) before trusting any number this package produces.

## Files

| File | Responsibility |
|---|---|
| `data_replay.py` | `HistoricalCandleReplay` (reads one symbol's candles from `storage/` via DuckDB) + `merge_chronological` (interleaves multiple symbols into one strictly time-ordered event stream). |
| `cost_model.py` | `FeeSchedule` (maker/taker), `SlippageModel` implementations (`FixedBpsSlippageModel`, `OrderBookDepthSlippageModel`), `compute_funding_payment` + `FundingSimulator` for perpetual funding settlement. |
| `risk_adapter.py` | `BacktestRiskApprover` — wraps `risk.dashboard_risk_gate.DashboardRiskGate`, the project's one concrete risk-check implementation, for synchronous use inside the backtest loop. |
| `engine.py` | `BacktestEngine` — the actual replay loop: feeds each bar to the strategy, risk-checks and fills the resulting orders, tracks a simulated position/cash ledger, and settles funding. `BacktestConfig`/`BacktestResult`/`BacktestFill` are the request/response shapes. |
| `metrics.py` | Pure functions over an equity curve + closing-trade PnL list: total return, max drawdown, Sharpe ratio, win rate, profit factor. |

## Usage

```python
from decimal import Decimal

from core.contract import ContractSpec
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from storage.duckdb_query import DuckDBQueryEngine
from storage.parquet_store import ParquetMarketDataStore
from strategy.ema_cross_trend_strategy import EmaCrossTrendStrategy

from backtest.cost_model import CostModel, FeeSchedule, FixedBpsSlippageModel
from backtest.data_replay import HistoricalCandleReplay, merge_chronological
from backtest.engine import BacktestConfig, BacktestEngine

symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="binance", native_symbol="BTCUSDT")
spec = ContractSpec(
    symbol=symbol,
    precision=PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")),
        min_notional=Decimal("10"),
    ),
    is_active=True,
)

replay = HistoricalCandleReplay(
    store=ParquetMarketDataStore(root="/data/market", table_name="candles"),
    query_engine=DuckDBQueryEngine(),
    exchange="binance",
    interval="1h",
)
candles = replay.load_candles(symbol, start_ms=..., end_ms=...)
events = list(merge_chronological({symbol: candles}))

config = BacktestConfig(
    exchange="binance",
    initial_cash=Decimal("100000"),
    cost_model=CostModel(
        fee_schedule=FeeSchedule(maker_fee_rate=Decimal("0.0002"), taker_fee_rate=Decimal("0.0004")),
        slippage_model=FixedBpsSlippageModel(slippage_bps=Decimal("5")),
    ),
    bars_per_year=Decimal(365 * 24),  # matches the 1h interval replayed above
)

strategy = EmaCrossTrendStrategy()
result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

print(result.metrics)          # BacktestMetrics(total_return_pct=..., max_drawdown_pct=..., ...)
print(result.equity_curve[-5:])  # last 5 (Timestamp, equity) points
```

For a multi-symbol strategy (e.g.
`strategy.momentum_rotation_strategy.MomentumRotationStrategy`), load each symbol's
candles separately and pass all of them to `merge_chronological({symbol_a: candles_a,
symbol_b: candles_b, ...})` — the engine then calls `on_market_data` once per event in
strict global time order, exactly as a live multi-symbol feed would.

## Why the same `Strategy`/risk contracts, not a backtest-only shortcut

`strategy.interfaces.Strategy.on_market_data` takes a `MarketSnapshot` (one symbol's
latest candle/tick/orderbook) and a `PortfolioSnapshot` (current positions/balances)
and returns `TargetPosition`/`OrderIntent` objects — nothing about that signature
mentions "backtest" or "live". `BacktestEngine.run` builds exactly those two objects
from its own simulated state and calls the strategy the same way
`exchange_interface.mock_adapter`-backed paper trading or
`execution.order_executor.SqliteOrderExecutor`-backed live trading would. A strategy
written and tested against this engine needs zero changes to run against the mock
adapter or a real exchange adapter, and vice versa.

The same discipline applies to risk: every simulated order is passed through
`backtest.risk_adapter.BacktestRiskApprover`, which wraps
`risk.dashboard_risk_gate.DashboardRiskGate` — the same class `execution.risk_gate
.DashboardRiskGateApprover` wraps for the real executor. A rejection reason string
produced by the risk gate means the same thing whether it came from a backtest run, a
dashboard rebalance preview, or a live order. **The backtest loop never skips the risk
check** — there is no code path in `engine.py` that fills an order without first
calling `risk_approver.approve()`.

## Cost model assumptions — read before trusting any number

1. **Fees**: a flat `maker_fee_rate`/`taker_fee_rate` pair (`FeeSchedule`), applied to
   fill notional. No VIP/volume fee-tier modeling, no fee-asset discount (e.g.
   paying fees in a platform token at a discount) — whatever two rates you configure
   apply uniformly for the whole run.
2. **Slippage**: the default, `FixedBpsSlippageModel`, pushes every fill a fixed
   number of basis points against the trader, **independent of order size**. This
   project's `storage/` layer only stores OHLCV candles — there is no historical
   order-book depth to simulate market impact against — so a fixed-bps estimate is the
   most honest simple model available given the data that actually exists.
   `OrderBookDepthSlippageModel` is also provided and unit-tested
   (`tests/test_backtest_cost_model.py`), but in practice it will almost always fall
   back to the fixed-bps model, because nothing in this delivery feeds it real
   historical order-book snapshots (`storage/` has no order-book backfill pipeline).
   See `cost_model.py`'s own docstrings for the full list of what each slippage model
   does *not* simulate (queue position, impact persisting into later bars, partial
   fills spread across time, latency).
3. **Fill price rule**: a `MARKET` order fills at the current bar's close price
   (plus slippage); a `LIMIT` order fills at its own limit price **only if the bar's
   `[low, high]` range touched it**, otherwise it is logged as an unfilled/rejected
   intent for that bar (no resting-across-bars simulation, no partial fills, no
   knowledge of whether the bar's high or low happened first).
4. **Funding**: `FundingSimulator` settles perpetual positions at UTC-aligned
   boundaries derived from `core.contract.FundingSchedule.interval_hours` (e.g. every
   8h at 00:00/08:00/16:00 UTC for a classic 3x/day schedule), using
   `compute_funding_payment` (long pays when the rate is positive, short receives, per
   the sign convention documented on that function). **Unless real historical
   `FundingEvent` data is supplied** via `FundingSimulator.funding_rate_history`
   (nothing in this delivery backfills that from `storage/` automatically — you must
   load and pass it yourself, in the same at-or-before, no-lookahead shape
   `rate_at_or_before` expects), every settlement uses one flat
   `assumed_funding_rate` for the whole run. Real funding rates vary continuously;
   treat the default as a deliberately crude placeholder, not reconstructed history.
5. **Trading rules**: order quantity/price rounding and minimum-notional rejection
   reuse `core.precision.PrecisionRule`/`PrecisionSpec` directly — the same precision
   model every adapter and the execution layer already use — rather than a second,
   backtest-only validator that could silently drift from the real one.

## Known limitations

* **No margin/leverage mechanics for perpetuals.** Equity is computed as
  `cash + sum(position_quantity * latest_price)` — the same simplified, spot-style
  notional accounting `TargetWeightStrategy`/`MomentumRotationStrategy` already use
  for their own equity estimates (see those modules' docstrings for the same caveat).
  Initial margin, maintenance margin, liquidation, and cross-vs-isolated margin
  pooling are not modeled at all; a backtest "long 50x leverage" position simply
  reflects a large notional against the same undifferentiated cash balance, with no
  liquidation risk ever triggered.
* **No intrabar price path.** Each OHLCV bar is reduced to one decision point and one
  fill price (the bar's close, or a touched limit price) — there is no simulation of
  what happened *within* the bar. A strategy that would have been stopped out
  intrabar and also would have re-entered later in the same bar cannot be
  distinguished from one that simply held through it.
* **No partial fills.** Every accepted order fills completely in the bar it is
  submitted, or not at all (a `LIMIT` order whose price was never touched). Real
  exchanges can partially fill large orders across time; this engine does not model
  that.
* **A rejected order is simply dropped for that bar**, not retried or queued — the
  strategy will typically re-request the same target on the next bar (most of this
  project's reference strategies recompute their target from scratch every call), but
  there is no persistence of "this intent is still pending" the way
  `execution.order_executor.SqliteOrderExecutor` has for live orders.
* **`BacktestRiskApprover`'s daily-loss-limit check uses the backtest's own simulated
  realized/unrealized PnL**, recomputed and pushed into the risk gate's state after
  every bar (`BacktestEngine.run`'s `risk_approver.sync_daily_pnl` call) — it does not
  reset at a calendar day boundary the way a production deployment's "daily" loss
  limit normally would; over a long backtest this check behaves more like a
  cumulative-loss limit than a true daily one. Treat it as a sanity rail during a
  backtest, not a faithful simulation of the dashboard's actual daily reset behavior.
* **Strategy exceptions do not abort the run.** If `strategy.on_market_data` raises,
  `BacktestEngine.run` records a warning in `BacktestResult.warnings` and treats that
  bar as producing no orders, then continues — this keeps one bad bar from discarding
  an entire run's results, but it means a `BacktestResult` with the metrics you expect
  can still have silently skipped bars; always check `result.warnings` before trusting
  a run's metrics.

## Testing — what was actually run, honestly

Consistent with this project's existing disclosure norm (root `DELIVERY_NOTES.md` §3f,
`execution/README.md` "Testing"): **pytest has never been executed against this
package in this development sandbox**, for the same reason stated in both of those
documents — this sandbox's Python execution tool blocks `sys.path`/`sys.modules`
mutation and `importlib` outright, so a bare `import core.order` (let alone a full
cross-package `pytest` run) cannot be made to resolve here; this project's packages are
siblings on disk, not an installed distribution.

What **was** done instead, as the closest honest substitute:

* `tests/test_backtest_cost_model.py`, `tests/test_backtest_metrics.py`,
  `tests/test_backtest_no_lookahead.py`, and `tests/test_backtest_engine.py` were
  written to this project's existing test conventions
  (plain `pytest`-style functions/classes, no fixtures beyond small local helpers) and
  checked with `ast.parse()` for syntax validity.
* The core numeric algorithms this package relies on — position-fill accounting
  (weighted-average entry on adds, realized-PnL on reduces/flips), funding-settlement
  boundary crossing, the multi-symbol chronological merge/tie-break, and every metric
  in `metrics.py` (total return, max drawdown, Sharpe ratio, win rate, profit factor)
  — were each **re-implemented as standalone Python snippets with no project imports
  at all** and actually executed in this sandbox's Python tool during development,
  with explicit `assert`s against hand-computed expected values (e.g. the funding-
  payment sign convention, the walk-the-book average-price calculation, the Sharpe
  annualization factor). Every one of those standalone runs passed. This is a strictly
  stronger verification step than `ast.parse()` alone, but it is **still not
  equivalent to running the actual `pytest` test files against the actual project
  code** — it confirms the arithmetic is right, not that `engine.py`'s control flow
  wires that arithmetic together exactly as written, free of typos, in the real
  module.
* `tests/test_backtest_engine.py`'s cash-accounting assertions (`test_fee_and_
  realized_pnl_match_hand_calculation`) were independently hand-verified with a
  `Decimal` calculation in the same way, and the expected values in that test were
  copied from that calculation's actual output rather than guessed.

**Do not treat any test in this package as passing** until someone actually runs
`pytest tests/test_backtest_*.py -v` in an environment with this project's
dependencies installed. Treat every claim in this README the way the root
`DELIVERY_NOTES.md` asks you to treat its own: reviewed-by-construction and, for the
specific pieces of arithmetic called out above, independently executed outside
`pytest` — but not proven correct by running the actual test suite.

## Disclaimer

This engine computes backtest statistics over one specific historical window, replayed
through a strategy that is itself explicitly labeled in `strategy/STRATEGY_LIBRARY.md`
and each strategy module's own docstring as a *reference reimplementation of a classic
paradigm*, not a production-tuned or live-verified trading system. A backtest result —
any backtest result, from any tool — is not evidence that a strategy "works," is
profitable, or will behave similarly on data it has not seen:

* **Past performance in a backtest does not represent future results.** Markets change
  regime; a parameter set that looks good on one historical window can perform
  arbitrarily differently on the next one.
* **The historical window used for any given run may be short, may not span multiple
  market regimes, and is subject to whatever gaps or quality issues exist in the
  underlying `storage/` data** — nothing in this package validates data completeness
  or quality beyond what `storage/duckdb_query.py`/`storage/parquet_store.py` already
  do.
* **The cost model is a simplified estimate, not a historically accurate
  reconstruction** of fees, slippage, or funding that would actually have been paid —
  see "Cost model assumptions" above.
* **This package does not, and is not intended to, produce or imply a trading
  recommendation.** It is a measurement tool. The numbers it prints are backtest
  statistics over stated assumptions, nothing more — no result from this engine should
  be read, quoted, or presented as a claim that any strategy "performed well" or is
  suitable for real capital.
