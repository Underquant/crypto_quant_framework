# `fixtures/p6` — golden event-driven backtest fixture

Deterministic regression fixture for the `quant-backtest` crate (P6). It replays a
self-contained perpetual-futures scenario that exercises market and resting-limit
execution, slippage, fees, UTC-aligned funding with a rate cap, weighted-average
position accounting, metrics and the replay hash.

## Files

| File | Contents |
| --- | --- |
| `scenario.json` | Complete `Scenario`: config, one Binance BTC/USDT linear-perpetual contract, a `scripted_orders` strategy and the 5 embedded events (JSON pretty). |
| `events.jsonl` | The same 5 `EventEnvelope` objects, one compact JSON per line (chronological). |
| `events_chunk_a.jsonl` | First 3 events (chunked-replay test: concatenating `a` + `b` must reproduce the identical hash). |
| `events_chunk_b.jsonl` | Last 2 events. |
| `golden_result.json` | Pretty-printed `BacktestResult` produced by the Rust example for this scenario. |

## Scenario summary

- Symbol: `binance:BTC/USDT:LINEAR_PERPETUAL`, price step `0.01`, quantity step
  `0.001`, min notional `50`; perpetual `contract_multiplier = 1`, funding every 8h
  with `funding_rate_cap = 0.0005`, placeholder maintenance/liquidation parameters.
- Config: `initial_cash = 10000`, cash accounting, maker fee `0.0002`, taker fee
  `0.0005`, fallback slippage `5` bps, `assumed_funding_rate = 0.0001`, funding
  enabled, default `DashboardRiskLimits` (`max_order_notional = 2000`, ...),
  `bars_per_year = 8760`, `allow_candle_range_fills = true`.
- Strategy (`scripted_orders`):
  - invocation 0 (bar closing 01:00, close 100, range 99–101): market BUY 1
    (`client_order_id = "mkt-1"`) and resting limit BUY 1 @ 96 (`"rest-96"`);
    the 01:00 candle range does not touch 96, so the limit rests.
  - invocation 1 (candle closing 09:00, range 94–106): limit SELL 1 @ 110
    (`"rest-110"`), never touched.
- Events: 01:00 candle (close 100, vol 1000), 02:00 `FundingEvent` (rate 0.0002),
  09:00 candle (O98 H106 L94 C105, vol 5000), 10:00 `TradeTick` (104 × 2, SELL),
  11:00 candle (O103 H104 L100 C102, vol 3000).

## Expected economics (hand-checked)

| Step | Result |
| --- | --- |
| Market BUY 1 @ 100 close | slippage 5 bps → fill `100.05`; taker fee `0.050025`; cash `9899.899975`. |
| 08:00 funding boundary crossed on the 09:00 candle | rate `0.0002` (observed at 02:00, within cap), mark `105`: payment `1 × 105 × 0.0002 = 0.021`; funding fill `realized_pnl = -0.021` at `ts = 1728028800000000000`; cash `9899.878975`. |
| Resting BUY 1 @ 96 touched by 09:00 candle range (low 94) | queue-ahead 0, volume 5000 → maker fill `96.00`; fee `0.0192`; cash `9803.859775`; position long 2, weighted entry `(100.05 + 96.00) / 2 = 98.025`. |
| 11:00 close 102 (range 100–104) | mark-to-market equity `9803.859775 + 2 × 102 = 10007.859775`; limit SELL @ 110 untouched → canceled `backtest_end`. |

Key outputs in `golden_result.json`: `final_cash = 9803.859775000`,
`final_equity = 10007.859775000`, `total_fees = 0.069225000`,
`total_funding_pnl = -0.0210000`, `num_trades = 0` (the only closing fill is the
funding settlement, which is excluded from trading win-rate/profit factor),
`replay_hash = c6370382d9acc7d3d5ec07cffec6d9b8`.

## Reproduce

```bash
# from the repository root
cargo run --release -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json \
  --events fixtures/p6/events.jsonl \
  --output /tmp/p6_result.json \
  --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8
```

The run writes the full result JSON to `/tmp/p6_result.json` (identical to
`golden_result.json` via the Rust golden test's parsed equality), prints a summary
line on stderr, exits non-zero if the hash does not match, and exits non-zero on any
input/validation error.

Chunked replay equivalence (must yield the same hash and result):

```bash
cat fixtures/p6/events_chunk_a.jsonl fixtures/p6/events_chunk_b.jsonl > /tmp/p6_chunked.jsonl
cargo run --release -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json \
  --events /tmp/p6_chunked.jsonl \
  --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8
```

The embedded `events` array in `scenario.json` is also equivalent; omitting
`--events` replays it directly. The `storage_replay` test writes these same 5 events
into a temporary `quant-storage` raw-layer store in reverse order and asserts that
loading through `--storage-root` (dedup + canonical sort) reproduces the golden hash
`c6370382d9acc7d3d5ec07cffec6d9b8`.

The committed P4 Parquet sample (`fixtures/p4/parquet_sample`) is a separate
multi-venue historical sample, not this 5-event golden set; it exercises the loader
on a real committed store. Filtering to `binance` / `BTC-USDT` replays 11 events and
produces hash `eccf971960793ffce22fa108ee75ece8` (with one sequence-gap warning):

```bash
cargo run --release -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json \
  --storage-root fixtures/p4/parquet_sample \
  --venue binance --symbol BTC-USDT \
  --expect-hash eccf971960793ffce22fa108ee75ece8
``` Rust tests in
`rust/crates/quant-backtest/tests/fixture_golden.rs` assert golden equality and the
hand-computed economics; `tests/test_rust_backtest_interop.py` compares the Python
`backtest/` baseline against the Rust example on separately constructed,
semantics-aligned scenarios (the Python baseline does not rest orders across bars,
so the resting `rest-96` fill above is an intentional Rust extension, not a bug).

## Python baseline differences (why this fixture is Rust-only golden)

The legacy Python `backtest/engine.py` only fills a limit order on the same bar whose
range touches it (otherwise it records a rejected fill); it has no order book,
latency, queue position or TTL, and it evaluates risk one order at a time. Rust
`quant-backtest` rests untouched limits, models queue position and partial fills, and
reports rejections as `OrderReport`s instead of `BacktestFill`s. This fixture
deliberately exercises resting behavior; exact Python↔Rust parity is tested on
scenarios where both engines share the same semantics, documented in
`docs/p6/DESIGN.md` and `docs/p6/BENCH.md`.
