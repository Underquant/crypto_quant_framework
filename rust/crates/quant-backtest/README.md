# quant-backtest

P6 deterministic event-driven backtest engine: explicit canonical clock, programmable
latency, queue-position / partial-fill / rejection simulation, stop/conditional
orders and strategy cancellation, slippage and fees, UTC-aligned perpetual funding,
optional margin ledger with partial forced liquidation and liquidation-price
estimation, cross-venue event alignment, `quant-storage` Parquet replay, optional
`quant-features`-driven strategy, PyO3 bindings and a reproducible replay hash. It
replays the same versioned `quant_events::EventEnvelope` stream used by the live data
path, so a recorded capture can be replayed offline bit-for-bit.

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
6. Trigger resting limit orders and pending stop orders from the new market data:
   candle `[low, high]` range (configurable; stop triggers use the same flag), trade
   prints, and book snapshot/delta updates (queue-position aware). Resting limit
   fills are processed before stop triggers at the same event.
7. Fire timers due exactly at `ts`.
8. Check forced liquidation in `Margin` mode (partial or full, see below).
9. Invoke the strategy (only for symbol-bearing events) through
   `Strategy::on_event` (defaults to `on_market`). `Cancel` actions run before the
   decision's new orders are submitted. A strategy error is recorded as a warning
   (`strategy {name} raised an error at {ts} ns: {msg}`) and never aborts the run.
10. Fire zero-latency arrivals created by the decision, re-check liquidation, and
    append one equity-curve point at `ts` when `record_equity_curve` is true (with it
    disabled `finish()` writes a single terminal point). Same-timestamp events are
    allowed.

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
| `order_ttl_ms` | `null` | Resting-order time-to-live from arrival/execution (for stop orders: from trigger); `null` = GTC to run end. |
| `funding_enabled` | `true` | Settle UTC-aligned funding boundaries for perpetuals. |
| `assumed_funding_rate` | `0` | Fallback rate when no `FundingEvent` at-or-before the boundary exists (capped by `funding_rate_cap`). |
| `risk_limits` | Python defaults | `max_order_notional=2000`, `max_total_notional_per_decision=10000`, `daily_loss_limit=1000`, `trading_halted=false`, `max_orders_per_decision=20`. |
| `leverage` | `1` | Leverage in `Margin` mode (`0 < leverage <= contract.max_leverage`). |
| `min_delta_quantity` | `0` | Dust threshold for `StrategyAction::Target`. |
| `allow_candle_range_fills` | `true` | Resting limits may fill when a closed candle's range touches the limit. |
| `bars_per_year` | `null` | Annualization factor for Sharpe (`null` = per-bar). |
| `risk_free_rate_per_bar` | `0` | Subtracted from per-bar returns before Sharpe. |
| `sequence_policy` / `symbol_sequence_policies` | `BINANCE_USDM` / `{}` | L2 book sequence validation policy. |
| `record_equity_curve` | `true` | Record one `EquityPoint` per event; `false` skips per-event points and `finish()` emits one terminal point (`num_bars=1`, `total_return_pct=0`, `sharpe_ratio=None`). |

Invalid combinations (negative cash, fee rates outside `[0, 1]`, zero leverage,
`order_ttl_ms = 0`, zero `max_orders_per_decision`, ...) fail with
`BacktestError::InvalidConfig`.

## Execution model

- **Order requests** (`OrderRequest`): market or limit, GTC / IOC / FOK, optional
  `stop_price` (stop-market / stop-limit), optional `reduce_only`, optional `pair_id`
  linking cross-venue legs and optional `client_order_id` (default `bt-{order_id}`).
  Every order receives an incrementing `order_id` and exactly one terminal
  `OrderReport` (with the rounded `stop_price` when set; omitted from JSON otherwise).
- **Pre-trade validation**: quantity rounded down to the quantity step
  (`QuantityRoundsToZero`), limit price rounded down for buys / up for sells,
  `min_notional` (`MinNotional`), unknown symbol (`UnknownContract`), malformed
  request (`InvalidOrder`).
- **Stop orders**: `stop_price > 0` (rounded half-up to the price tick, must stay
  positive) and `GTC` only (IOC/FOK rejected as `InvalidOrder`). A stop order still
  arrives after latency; before the trigger it waits with `stop_price = Some(...)`,
  consumes no TTL and is not matched. Buy stops trigger when candle `high` or trade
  price `>= stop_price`; sell stops when candle `low` or trade price `<= stop_price`
  (candle triggers only when `allow_candle_range_fills` is true). On trigger the
  order executes at the trigger timestamp with the current market state: stop-market
  walks the book/mark+slip, stop-limit crosses or rests as a normal GTC limit with
  TTL measured from the trigger. Unfilled stop orders are canceled with
  `BacktestEnd` at finish.
- **Cancel action** (`StrategyAction::Cancel { order_id, client_order_id, symbol }`):
  all provided filters are ANDed; with every filter `None` every working order is
  canceled (including not-yet-arrived and pending-stop orders). Cancels in a decision
  execute before that decision's new orders are submitted. Canceled orders get
  `status = Canceled`, `cancel_reason = strategy_cancel`, `completed_at_ns = ts`.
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
  configured leverage. If equity falls below summed maintenance margin
  (`|qty| * mark * multiplier * maintenance_margin_rate`), symbols are processed one
  at a time in canonical order: working orders (including pending stops) are canceled
  (`Liquidated`), then `deficit = maintenance - equity` is covered by closing
  `min(|qty|, round_up_to_step(deficit / (mark * multiplier * (mmr - fee_rate))))`
  at mark as a partial or full liquidation (`reason` starts with `partial
  liquidation:` or `liquidation:`), and equity/maintenance are recomputed before
  continuing. `estimated_liquidation_price(symbol)` and
  `PositionView.liquidation_price` expose the closed-form single-position cross-margin
  estimate. Spot positions in `Margin` mode stay on a spot-value basis.
- **Cross-venue**: per-venue latency and clock offsets apply independently to each
  symbol; `pair_id` is preserved on orders and fills so two-legged scenarios can be
  audited together.

## Accounting modes

`AccountingMode::Cash` is the default and matches the Python ledger exactly:

- buy: `cash -= quantity * price * multiplier; cash -= fee`
- sell: `cash += quantity * price * multiplier; cash -= fee`
- equity: `cash + sum(position_qty * mark_price * multiplier)`

`AccountingMode::Margin` is additive and only changes perpetual handling. It is
documented as a simplified isolated-style ledger: funding adjusts cash (and therefore
equity and available margin), partial liquidation uses the contract's flat
maintenance/fee rates, and there is no portfolio cross-margin pool, tiered
maintenance schedule or ADL/insurance fund — contracts supply placeholder maintenance
parameters (`RiskParamSource::Placeholder`).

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
multiple chunks, from a `quant-storage` raw store or repeatedly produces the identical
hash; changing any output or input that affects outputs changes it. `--expect-hash
<hex>` fails with `BacktestError::HashMismatch` (non-zero exit code, `replay hash
mismatch: expected ..., got ...`).

Metric ratios keep native `rust_decimal` division instead of emulating Python's
28-significant-digit `decimal` context; the Python comparison tests use `1e-20`
relative tolerance for ratios and `1e-9` for Sharpe (f64 order) while cash, fees,
per-fill PnL, positions and equity match exactly. Rationale is recorded in
`docs/p6/DESIGN.md` §5.1 / §6.2.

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
equity, unrealized/realized PnL, margin used/available, positions with optional
`liquidation_price`, open orders), and returns `Vec<StrategyAction>`
(`Order(OrderRequest)`, `Target { symbol, target_quantity }` or `Cancel { order_id,
client_order_id, symbol }`). Override `on_event(envelope, market, portfolio)` when a
strategy needs the raw envelope (the default forwards to `on_market`). Built-in
strategies and their `StrategySpec` JSON forms: `scripted_targets`
(`{"0":"1","1":"0"}`), `scripted_orders` (order lists per invocation), `noop`, and
(with the `features` feature, default on) `feature_momentum`
(`{"kind":"feature_momentum","interval":"1s","signal":"cvd_delta","threshold":"0.5","quantity":"1"}`),
which feeds a private `quant-features` `FeatureEngine` and emits `Target` changes when
the selected signal (`ofi`, `multi_level_ofi`, `cvd_delta`, `trade_imbalance`,
`oi_delta`) crosses `±threshold`.

`engine.portfolio_snapshot()` returns the current `PortfolioView`;
`engine.estimated_liquidation_price(&symbol)` returns the analytic margin-mode
liquidation-price estimate.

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
return, drawdown, trades) is printed to stderr. The same CLI is available as a
dependency-free binary (`cargo run -p quant-backtest --bin quant-backtest -- ...`)
and supports `--output` parent-directory creation.

With the default `storage` feature events can be loaded from the raw layer of a
`quant-storage` Parquet root (`Scenario::with_storage_events(root, &QueryFilter)` or
CLI `--storage-root <dir> [--venue <v>] [--symbol <partition>] [--start-ns <ns>]
[--end-ns <ns>]`): the loader opens the store read-only, reads raw envelopes, removes
duplicate `event_id`s, sorts by `(canonical_ts, original_index)`, and errors with
`InvalidScenario` if the root is missing or not a directory. Fixture contents and how
to reproduce the golden result are documented in `fixtures/p6/README.md`.

Python users can call `crypto_quant_core.run_backtest_scenario_json(scenario_json,
events_jsonl=None)` (returns the result JSON string) and
`backtest_replay_hash(...)` (returns the 32-hex replay hash); both are exercised in
`tests/test_rust_backtest_pyo3.py` and declared in `stubs/crypto_quant_core.pyi`.

## Tests and benchmarks

```bash
cargo test -p quant-backtest
cargo bench -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2
```

Test coverage (76 tests with default features, 66 with `--no-default-features`):
module unit tests (position ledger, UTC funding boundaries, spot round trip, funding
charge, out-of-order rejection, replay hash stability, scenario helpers, CLI error
path, storage root validation), `tests/accounting_funding.rs`,
`tests/execution_microstructure.rs`, `tests/determinism_and_interop.rs`,
`tests/fixture_golden.rs`, `tests/storage_replay.rs` (Parquet round trip → golden
hash, filters, P4 sample, CLI binary), `tests/runtime_options.rs` (no equity curve,
funding >100k boundary, Decimal overflow), `tests/cli_exit_code.rs` (exit codes,
`--expect-hash` mismatch, stdout/stderr contract), `tests/margin_rules.rs`
(liquidation-price estimate, partial liquidation, funding vs available margin),
`tests/matching_orders.rs` (stop-market/stop-limit triggers, TTL from trigger,
rejections, Cancel filters), `tests/candle_vs_tape.rs` (candle-range vs tape-only,
multi-symbol shared cash) and `tests/feature_strategy.rs` (`feature_momentum` spec,
fills, cost sensitivity, invalid configs). Two crate-level doctests are compiled (and
the golden one executed).

Benchmarks: 6 Criterion benchmarks (`candle_noop_1000`, `candle_noop_1000_no_curve`,
`candle_market_orders_1000`, `limit_touched_1000`, `book_delta_matching_1001`,
`candle_multi_symbol_4000`) with a regression gate:

```bash
python3 rust/scripts/bench_gate.py   # reads rust/target/criterion + bench_budget.json
```

`examples/soak.rs` drives synthetic 0.2–1M event runs for throughput/RSS/determinism
checks. Measured numbers are recorded in `docs/p6/BENCH.md`; the Python baseline
comparison lives in `tests/test_rust_backtest_interop.py`,
`tests/test_rust_backtest_pyo3.py` and `docs/p6/DESIGN.md`.

## Limitations

- Single-threaded, single-writer in-memory engine; one strategy instance and one
  pass over the event stream. `run`/`finish` allocate the full output vectors in
  memory.
- Events must be globally non-decreasing in canonical time; out-of-order events are
  rejected rather than buffered (no watermark/replay queue).
- Book-walking uses the top 25 visible levels for strategy views while matching
  walks all levels held by the `L2OrderBook`; no hidden/iceberg/TWAP orders,
  self-trade prevention or exchange matching-engine priority rules beyond a single
  queue-ahead counter per resting order. Stop orders are GTC stop-market/stop-limit
  only; TTL is not consumed before the trigger.
- Funding history is derived only from received `FundingEvent`s; the assumed rate is
  a flat fallback. Margin mode uses a single flat leverage and placeholder
  maintenance parameters, may partially liquidate, and has no cross-margin pool,
  tiered maintenance or auto-deleveraging rules.
- The candle-range fill model is a conservative approximation: it cannot know
  intrabar path, so it assumes the candle trades through a touched limit with at
  most the candle volume ahead of the order in queue.
- No short selling restrictions, borrow fees, option/spot-margin rules, or
  multi-currency cash accounts (single `quote_asset`).
- Strategy code is sync and cannot do I/O; multi-currency cash accounts,
  multi-strategy portfolio allocation, historical L2 datasets and real-strategy
  comparisons are tracked in `docs/p6/TODO.md`.
