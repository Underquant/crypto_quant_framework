# quant-features

P5 incremental order-flow feature engine: fourteen microstructure / derivatives
features per instrument over fixed bars from **100ms to 15 minutes**, with
bit-identical offline batch and online incremental results and no look-ahead.

## Features

All values are exact `rust_decimal::Decimal`; `feature_values` never uses
floating point (log/sqrt use `rust_decimal::MathematicalOps` with checked
domains).

| Field | Definition |
| --- | --- |
| `ofi` | Cont–Kukanov–Stoikov top-of-book Order Flow Imbalance accumulated over accepted book updates inside the bar: bid contributes `+new_qty` on price up, `new_qty - old_qty` on unchanged price, `-old_qty` on price down; ask contributes `-new_qty` on price down, `old_qty - new_qty` on unchanged price, `+old_qty` on price up. |
| `multi_level_ofi` | Same OFI formula applied to aligned level indices `0..depth_levels` on both sides, summing both sides; missing levels are treated as quantity removal (bid `-old_qty` / ask `+old_qty`) or addition (bid `+new_qty` / ask `-new_qty`). |
| `obi` | Top-of-book Order Book Imbalance `(bid_qty - ask_qty) / (bid_qty + ask_qty)` at bar close. |
| `depth_imbalance` | `(sum_bid_qty - sum_ask_qty) / (sum_bid_qty + sum_ask_qty)` over the top `depth_levels` levels at bar close. |
| `microprice` | `(ask * bid_qty + bid * ask_qty) / (bid_qty + ask_qty)` at bar close. |
| `spread` | `best_ask - best_bid` at bar close. |
| `cvd` | Cumulative volume delta since engine start/reset (`buy_volume - sell_volume` summed across all bars). |
| `cvd_delta` | Signed trade volume `buy_volume - sell_volume` within the bar. |
| `trade_imbalance` | `(buy_volume - sell_volume) / (buy_volume + sell_volume)` within the bar (0 if no volume). |
| `realized_vol` | `sqrt(sum(ln(p_t / p_{t-1})^2))` over consecutive trade-to-trade prices within the bar (not annualized; 0 with fewer than two trades). |
| `slope` | OLS slope of trade price against milliseconds since bar open (`price units / ms`); 0 with fewer than two trades or zero time variance. |
| `liquidity_withdrawal` | Maximum peak-to-trough drawdown of the top-`depth_levels` total (bid+ask) depth within the bar as a fraction of the running peak depth; snapshots reset the peak baseline (no fake withdrawal), gaps suspend updates. |
| `cross_venue_lead_lag` | Rolling Pearson correlation between the leader's bar return at `t - lag` and the follower's bar return at `t`; populated only on configured follower symbols (zero otherwise). Bars without a close mark or missing leader history are skipped. |
| `funding_zscore` | `(latest_rate - mean) / population_stddev` over the last `funding_window` funding observations; 0 until 3 observations or when std is zero. |
| `oi_delta` | Latest open interest minus open interest at bar open (bar-open OI is the previous bar's last OI, or the first observation in the bar if none existed). |
| `oi_delta_pct` | `oi_delta / oi_at_bar_open` (0 when bar-open OI is zero/unknown). |

Additional context fields: `mid_price` (last usable book mid at bar close),
`last_trade_price` (carried across bars), `trade_count`, `volume`,
`book_usable`.

## Intervals

`FeatureInterval`: `100ms`, `250ms`, `500ms`, `1s`, `5s`, `15s`, `1m`, `5m`,
`15m` (aliases `1sec`/`1000ms` accepted on parse). Bars are left-closed /
right-open `[open_ns, close_ns)`, aligned to `floor(ts_ns / duration_ns) *
duration_ns` in UTC epoch nanoseconds. Empty bars are never synthesized.

## Semantics

- **Event time**: the effective timestamp is envelope `exchange_ts_ns` if
  present, otherwise `receive_ts_ns`. Events must arrive in non-decreasing
  effective timestamp order across all symbols; out-of-order events are
  rejected with `FeatureError::OutOfOrderTimestamp` (symbol, last, received).
- **Emission**: `FeatureEngine::on_envelope` returns bars whose exclusive close
  boundary has been reached before applying the event. `finish()` flushes the
  final open bar(s); calling it again returns an empty vector and the engine
  remains usable. Emission order is deterministic: `(window_close_ns, symbol
  canonical)`.
- **Gap / invalid book**: book-derived features are suspended after a sequence
  gap (`ApplyOutcome::Gap`, explicit `GapEvent`, or validation failure) until a
  fresh snapshot. During suspension `book_usable=false`, and `obi`,
  `depth_imbalance`, `microprice`, `spread`, `mid_price` are zero. OFI already
  accumulated before the gap remains in that bar as historical flow. A snapshot
  resets the OFI multi-level baseline and the liquidity-withdrawal peak.
- **Snapshot-only venues** (e.g. Hyperliquid) require a per-symbol policy via
  `with_symbol_sequence_policy(symbol, SequencePolicy::HyperliquidSnapshotOnly)`;
  otherwise snapshots without sequence are unusable.
- **Cross-venue bars**: returns use each bar's close mark (`mid_price` if
  positive, else `last_trade_price`). Missing bars are not forward-filled; a
  pair sample requires both instruments' closes at the needed buckets. A
  follower feature returns the rolling correlation over the available pairs
  (0 until 3 pairs or zero variance).
- **No look-ahead**: every emitted bar only depends on events inside its window
  or earlier. Tests verify prefix/truncated streams and mutated future events
  never change bars whose `window_close_ns <= cutoff`.

## Rust usage

```rust
use quant_features::{
    compute_batch, CrossVenuePair, FeatureConfig, FeatureEngine, FeatureInterval,
};

let config = FeatureConfig::new(FeatureInterval::S1)
    .with_depth_levels(5)
    .with_funding_window(30)
    .with_cross_venue_window(20)
    .with_cross_venue_lag(1)
    .with_cross_venue_pair(CrossVenuePair::new(leader, follower));

// Offline batch (same engine under the hood)
let bars = compute_batch(&envelopes, config.clone())?;

// Online incremental
let mut engine = FeatureEngine::new(config)?;
for envelope in &envelopes {
    for bar in engine.on_envelope(envelope)? {
        // emit downstream
    }
}
for bar in engine.finish()? {
    // final open bars
}
```

JSON helpers: `engine.on_envelope_json(json)`, `engine.on_envelopes_json(json_array)`,
`compute_batch_json(json_array, config)`. `FeatureBar` / `FeatureValues` derive
`Serialize`/`Deserialize`; `FeatureInterval` serializes as its canonical label.

## Example

```bash
cargo run --release -p quant-features --example features -- \
  --input fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5
```

Prints one compact `FeatureBar` JSON per line on stdout and a summary JSON
(`events`, `bars`, `symbols`, `interval`) on stderr. The fixture is the sorted
P4 sample stream (13 events, two venues, every event kind).

## Python (PyO3)

`quant-py` re-exports the engine as `crypto_quant_core.PyFeatureEngine` /
`PyFeatureBar` / `PyFeatureValues` / `PyFeatureInterval`, plus the module-level
`compute_features_batch_json` and `feature_intervals`. The engine exposes
`on_event_json`, `on_events_json`, `finish`, and `reset`; decimal values are
returned as exact strings (`to_dict` returns plain Python dicts of strings /
ints / bools); invalid config/interval/out-of-order events raise
`ValueError` subclasses. See `rust/crates/quant-py/README.md` and
`tests/test_rust_features.py`.

## Tests and benchmarks

```bash
cargo test -p quant-features
cargo test -p quant-features --test parity_and_lookahead
cargo bench -p quant-features --bench feature_bench -- --warm-up-time 1 --measurement-time 2
```

Test coverage: `feature_math` (exact per-feature math, gap/snapshot/stale
paths, all 9 intervals), `parity_and_lookahead` (online vs offline for every
interval, chunked feeds, JSON helpers, prefix and future-mutation no-look-ahead),
`edge_cases` (config validation, out-of-order, invalid envelope/JSON, snapshot-only
policy, multi-symbol ordering, CVD carry-over) plus module unit tests for
intervals, math and Pearson correlation. Measured numbers are recorded in
`docs/p5/BENCH.md`.

## Limitations

- Event timestamps must be globally non-decreasing; out-of-order/replay
  buffering (watermarks) is not implemented yet (P5-TODO).
- Cross-venue lead-lag requires `cross_venue_lag >= 1` (same-bar lead-lag is not
  supported) and at least 3 synchronized pairs; missing bars reduce samples.
- Realized volatility is per-bar, not annualized; `slope` uses millisecond time
  resolution.
- Single-writer in-memory state per engine; persistence/feature storage is
  future work (P5-TODO).
- Funding z-score uses population standard deviation and raw funding
  observations (no settlement filtering); OI delta uses whatever OI events the
  upstream adapter publishes.
- Exchange adapters do not yet emit OI/liquidation/metadata events (P4-TODO);
  the feature engine is ready to consume them when they do.
