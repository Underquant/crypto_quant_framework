# quant-backtest

P6 deterministic event-driven backtest engine: explicit canonical clock, programmable
latency, queue-position / partial-fill / rejection simulation, slippage and fees,
UTC-aligned perpetual funding, optional margin ledger with forced liquidation,
cross-venue event alignment and a reproducible replay hash. It replays the same
versioned `quant_events::EventEnvelope` stream used by the live data path, so a
recorded capture can be replayed offline bit-for-bit.

The engine is an **offline simulation and accounting tool**. It never connects to a
venue, never touches real funds, and does **not** claim or measure strategy
profitability.

## Event processing order

Each `EventEnvelope` goes through a fixed sequence (all timestamps in canonical
nanoseconds):

1. `validate()` the envelope; look up the contract for the payload symbol
   (`BacktestError::MissingContract` if absent).
2. Canonical timestamp = payload timestamp (candle `close_time`, gap `detected_at`,
   otherwise payload exchange timestamp or envelope timestamp) plus the configured
   per-venue clock offset. A timestamp earlier than the previous event returns
   `BacktestError::OutOfOrderTimestamp`.
3. Fire timers strictly before `ts`: order arrivals and TTL expiries.
4. Apply the payload to per-symbol market state (last price, last candle/trade,
   funding-rate history, L2 book + bounded `BookView` of top 25 levels).
5. Settle due perpetual funding boundaries `(prev, now]` using the updated mark price.
6. Trigger resting limit orders from the new market data:
   candle `[low, high]` range (configurable), trade prints, and book snapshot/delta
   updates (queue-position aware).
7. Fire timers due exactly at `ts`.
8. Check forced liquidation in `Margin` mode.
9. Invoke the strategy (only for symbol-bearing events). A strategy error is recorded
   as a warning (`strategy {name} raised an error at {ts} ns: {msg}`) and never aborts
   the run.
10. Fire zero-latency arrivals created by the decision, re-check liquidation, and
    append one equity-curve point at `ts`. Same-timestamp events are allowed.

No event is silently dropped: sequence gaps in the book invalidate it with a warning
until the next snapshot, order-book gaps and strategy errors are warnings, and every
order request ends with a terminal `OrderReport`.

## Configuration

`BacktestConfig` (`serde(default)`, all decimal fields are exact strings in JSON):

| Field | Default | Meaning |
| --- | --- | --- |
| `initial_cash` | `100000` | Starting cash/wallet balance. |
| `quote_asset` | `USDT` | Informational quote asset. |
| `accounting` | `cash` | `cash` = full-notional ledger matching Python `backtest.engine`; `margin` = perpetual margin ledger. |
| `fee_schedule.maker_fee_rate` / `taker_fee_rate` | `0.0002` / `0.0005` | Linear fee on `quantity * price * multiplier`. |
| `slippage.fallback_slippage_bps` | `5` | Adverse bps applied only when no usable L2 book exists. |
| `latency_ms` / `venue_latency_ms` / `symbol_latency_ms` | `0` | Submission-to-arrival delay; per-symbol overrides venue overrides global. |
| `venue_clock_offset_ns` | `{}` | Added to venue event timestamps to obtain canonical time. |
| `order_ttl_ms` | `null` | Resting-order time-to-live from arrival (`null` = GTC to run end). |
| `funding_enabled` | `true` | Settle UTC-aligned funding boundaries for perpetuals. |
| `assumed_funding_rate` | `0` | Fallback rate when no `FundingEvent` at-or-before the boundary exists (capped by `funding_rate_cap`). |
| `risk_limits` | Python defaults | `max_order_notional=2000`, `max_total_notional_per_decision=10000`, `daily_loss_limit=1000`, `trading_halted=false`, `max_orders_per_decision=20`. |
| `leverage` | `1` | Leverage in `Margin` mode (`0 < leverage <= contract.max_leverage`). |
| `min_delta_quantity` | `0` | Dust threshold for `StrategyAction::Target`. |
| `allow_candle_range_fills` | `true` | Resting limits may fill when a closed candle's range touches the limit. |
| `bars_per_year` | `null` | Annualization factor for Sharpe (`null` = per-bar). |
| `risk_free_rate_per_bar` | `0` | Subtracted from per-bar returns before Sharpe. |
| `sequence_policy` / `symbol_sequence_policies` | `BINANCE_USDM` / `{}` | L2 book sequence validation policy. |

Invalid combinations (negative cash, fee rates outside `[0, 1]`, zero leverage,
`order_ttl_ms = 0`, zero `max_orders_per_decision`, ...) fail with
`BacktestError::InvalidConfig`.

## Execution model

- **Order requests** (`OrderRequest`): market or limit, GTC / IOC / FOK, optional
  `reduce_only`, optional `pair_id` linking cross-venue legs and optional
  `client_order_id` (default `bt-{order_id}`). Every order receives an incrementing
  `order_id` and exactly one terminal `OrderReport`.
- **Pre-trade validation**: quantity rounded down to the quantity step
  (`QuantityRoundsToZero`), limit price rounded down for buys / up for sells,
  `min_notional` (`MinNotional`), unknown symbol (`UnknownContract`), malformed
  request (`InvalidOrder`).
- **Decision-level risk** (applied to the batch produced by one strategy decision and
  rejecting the whole batch): kill switch `TradingHalted`, cumulative loss rail
  `DailyLossLimit` (realized + unrealized PnL `<= -limit` evaluated before matching),
  `MaxOrdersPerDecision`, `MaxOrderNotional`, `MaxTotalNotional`.
- **Per-order risk**: `ReduceOnly` (rejects opens/increases, clamps oversized
  closes), `InsufficientMargin` in `Margin` mode.
- **Market orders**: when a usable L2 book exists, walk the opposite side level by
  level (taker, book price, partial fills); otherwise fill at the mark price with
  `fallback_slippage_bps`. Any unfillable remainder is `Canceled` with
  `InsufficientLiquidity` (or `IocRemainder` for a limit IOC).
- **Limit orders**: cross the book immediately when marketable (taker); otherwise
  rest with `queue_ahead` equal to the visible same-side level quantity. FOK orders
  must fill the entire rounded quantity immediately or are rejected with
  `FokUnfillable` (no partial fills).
- **Resting fills**: candle range touch consumes `queue_ahead` by the candle volume
  first and fills the remainder at the limit price as maker; trade prints on the
  resting side consume queue then fill up to the print quantity (maker); book updates
  refresh queue (`snapshot` resets, `delta` takes the minimum) and fill when the
  opposite side becomes marketable (maker). Default is `allow_candle_range_fills =
  true`; disable it for strict tape-only fills.
- **Fees and PnL**: `fee = quantity * price * multiplier * rate` (maker/taker, or
  `liquidation_fee_rate` on liquidation). Position ledger matches the Python
  baseline: weighted-average entry, reduce realizes
  `reduce_qty * direction * (fill_price - entry) * multiplier`, flips close then
  reopen at the fill price.
- **Funding**: settlement occurs at every UTC-aligned multiple of the contract's
  `interval_hours` inside `(prev_event_ts, now]`. Rate is the last `FundingEvent`
  at-or-before the boundary (else `assumed_funding_rate`), capped by
  `funding_rate_cap`. `payment = position_qty * mark * multiplier * rate`; longs pay
  positive rates. Each settlement emits a `Fill` of kind `funding` with
  `side = None`, `fee = 0` and `realized_pnl = -payment`; funding is excluded from
  trading win-rate / profit-factor / `num_trades` and reported separately as
  `total_funding_pnl`.
- **Margin mode** (`accounting = "margin"`, perpetual contracts only): cash moves by
  realized PnL, fees and funding; equity = `cash + spot_value + perp_unrealized`;
  initial margin per new exposure must fit within `equity - margin_used` at the
  configured leverage; if equity ever falls below summed maintenance margin
  (`|qty| * mark * multiplier * maintenance_margin_rate`), working orders for the
  symbol are canceled (`Liquidated`) and the position is closed at mark with the
  liquidation fee. Spot positions in `Margin` mode stay on a spot-value basis.
- **Cross-venue**: per-venue latency and clock offsets apply independently to each
  symbol; `pair_id` is preserved on orders and fills so two-legged scenarios can be
  audited together.

## Accounting modes

`AccountingMode::Cash` is the default and matches the Python ledger exactly:

- buy: `cash -= quantity * price * multiplier; cash -= fee`
- sell: `cash += quantity * price * multiplier; cash -= fee`
- equity: `cash + sum(position_qty * mark_price * multiplier)`

`AccountingMode::Margin` is additive and only changes perpetual handling. It is
documented as a simplified isolated-style ledger: funding is settled against cash
only (it does not adjust margin requirements directly), and there is no portfolio
cross-margin pool or tiered maintenance schedule — contracts supply placeholder
maintenance parameters (`RiskParamSource::Placeholder`).

## Metrics and replay hash

`BacktestMetrics` contains the seven Python-compatible fields (`total_return_pct`,
`max_drawdown_pct`, `sharpe_ratio`, `win_rate_pct`, `profit_factor`, `num_trades`,
`num_bars`, identical formulas and `None` semantics, including the float-based
Sharpe conversion) plus exact attribution fields: `initial_cash`, `final_equity`,
`net_pnl`, `gross_profit`, `gross_loss`, `total_fees`, `total_funding_pnl`,
`peak_equity`, `max_drawdown_abs`, fill/order/liquidation counts,
`total_traded_quantity`, `total_traded_notional`, `order_status_counts` and
`fill_kind_counts`.

`BacktestResult::replay_hash` is a 128-bit FNV-1a digest (32 lowercase hex chars)
over `initial_cash`, `final_cash`, `final_equity`, `events_processed`,
`strategy_invocations`, every fill, order, final position, equity point, all metrics
and warnings, prefixed with the domain tag `quant-backtest-v1`. Decimal values are
hashed in normalized string form. Replaying the same scenario in one chunk, in
multiple chunks or repeatedly produces the identical hash; changing any output or
input that affects outputs changes it. `--expect-hash <hex>` in the example fails
the run on mismatch.

## Rust usage

```rust
use quant_backtest::{BacktestConfig, BacktestEngine, OrderRequest, ScriptedOrderStrategy};
use quant_core::OrderSide;
use std::collections::BTreeMap;

let config = BacktestConfig::default();
let mut engine = BacktestEngine::new(
    config,
    vec![contract],
    Box::new(ScriptedOrderStrategy::new(BTreeMap::from([(
        0usize,
        vec![OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1"))],
    )]))),
)?;
engine.process_events(events)?; // or process_envelope(&event) / process_event(event)
let result = engine.finish()?;
println!("{} {}", result.replay_hash, result.metrics.total_return_pct);
```

`BacktestEngine::with_default_strategy(config, contracts)` builds a no-op engine.
`process_envelope(&EventEnvelope)` is the zero-copy hot path; `process_event` takes
ownership; `run(events)` consumes the engine and returns the finished result.
Calling `finish()` twice or processing events after `finish()` returns
`BacktestError::InvalidConfig`.

`Strategy` receives a `MarketView` (symbol, canonical timestamp, event kind, candle,
trade, bounded book view, funding rate, mark price) and a `PortfolioView` (cash,
equity, unrealized/realized PnL, margin used/available, positions, open orders), and
returns `Vec<StrategyAction>` (`Order(OrderRequest)` or `Target { symbol,
target_quantity }`). Two scripted strategies and their `StrategySpec` JSON forms are
built in: `scripted_targets` (`{"0":"1","1":"0"}`, signed target quantity per
invocation) and `scripted_orders` (order lists per invocation); `noop` never trades.

## Scenario JSON, example and fixtures

A `Scenario` combines `config`, `contracts`, `strategy` (defaults to `noop`) and
optional embedded `events`; events can be overridden by JSONL (`events.jsonl`, one
`EventEnvelope` per line; parse errors report the 1-based line number).

```bash
cargo run --release -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json \
  --events fixtures/p6/events.jsonl \
  --output /tmp/p6_result.json \
  --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8
```

The full `BacktestResult` is written as pretty JSON to `--output` (or stdout) and a
compact summary (`replay_hash`, event/order/fill/warning counts, final cash/equity,
return, drawdown, trades) is printed to stderr. Fixture contents and how to
reproduce the golden result are documented in `fixtures/p6/README.md`.

## Tests and benchmarks

```bash
cargo test -p quant-backtest
cargo bench -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2
```

Test coverage: module unit tests (position ledger, UTC funding boundaries, spot
round trip, funding charge, out-of-order rejection, replay hash stability, scenario
helpers), `tests/accounting_funding.rs` (exact ledger/fees/slippage/multiplier/
funding/cap/short-short/flip metrics/Sharpe/drawdown/margin validation),
`tests/execution_microstructure.rs` (rounding, min notional, all rejection reasons,
daily-loss rail, reduce-only, limit touch/rest/expiry, IOC/FOK, book-walk partial
fills, marketable limit rest-and-fill, queue position, trade prints, latency, book
gaps, margin admission/liquidation), `tests/determinism_and_interop.rs` (chunked
replay hashes, prefix/no-look-ahead, cross-venue two-leg latency + clock offset +
`pair_id`, strategy error warnings, scenario JSON/JSONL round trip, terminal audit
reports, input validation, liquidation event visibility) and `tests/fixture_golden.rs`
(golden fixture equality + hand-computed economics). Measured numbers are recorded in
`docs/p6/BENCH.md`; the Python baseline comparison lives in
`tests/test_rust_backtest_interop.py` and `docs/p6/DESIGN.md`.

## Limitations

- Single-threaded, single-writer in-memory engine; one strategy instance and one
  pass over the event stream. `run`/`finish` allocate the full output vectors in
  memory.
- Events must be globally non-decreasing in canonical time; out-of-order events are
  rejected rather than buffered (no watermark/replay queue).
- Book-walking uses the top 25 visible levels for strategy views while matching
  walks all levels held by the `L2OrderBook`; no hidden/iceberg liquidity and no
  exchange matching-engine priority rules beyond a single queue-ahead counter per
  resting order.
- Funding history is derived only from received `FundingEvent`s; the assumed rate is
  a flat fallback. Margin mode uses a single flat leverage and placeholder
  maintenance parameters, settles funding against cash, and has no cross-margin pool
  or tiered/auto-deleveraging rules.
- The candle-range fill model is a conservative approximation: it cannot know
  intrabar path, so it assumes the candle trades through a touched limit with at
  most the candle volume ahead of the order in queue.
- No short selling restrictions, borrow fees, option/spot-margin rules, or
  multi-currency cash accounts (single `quote_asset`).
- Strategy code is sync and cannot do I/O; large-scale multi-strategy portfolios,
  Parquet candle loading (via `quant-storage`), PyO3 bindings and real-strategy
  comparisons are tracked in `docs/p6/TODO.md`.
