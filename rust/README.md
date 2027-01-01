# Rust Quant Engine (P1 + P2 + P3 + P4 + P5 + P6)

Incremental Rust core for `crypto_quant_framework`. This workspace does **not**
replace any Python module; it exposes a compiled extension `crypto_quant_core`
through PyO3 so the Python research/control layer can share exact numeric and
event-book primitives with future high-performance Rust pipelines.

## Workspace layout (P1 + P2 + P3 + P4 + P5 + P6)

| Crate | Responsibility |
| --- | --- |
| `quant-core` | `InstrumentId`, `VenueId`, `MarketType`, `ContractSpec`, `Price`, `Quantity`, `Money`, `TimestampNs` + `EventTimestamps`, `PrecisionRule`/`PrecisionSpec`, `Order` state machine, `QuantError` |
| `quant-events` | `EventEnvelope` (schema version + stream sequence), `MarketEvent`, `OrderBookSnapshot`, `OrderBookDelta`, `TradeTick`, `FundingEvent`, `Candle`, `ConnectionStateEvent`, `GapEvent` |
| `quant-orderbook` | `SequenceValidator` (Binance `U`/`u`/`pu`), `L2OrderBook` reconstruction, snapshot recovery, gap invalidation, Criterion benchmarks |
| `quant-py` | PyO3 bindings exposed as `crypto_quant_core` via maturin |
| `quant-gateway` (P2) | Shared gateway infrastructure: validated config, bounded drop-counting event queue, integer exponential backoff, weight token bucket with 429 penalty, connection/heartbeat state machine, loopback `testkit` mock WS/HTTP servers |
| `quant-binance` (P2) | Binance USD-M Futures **public** market data: `exchangeInfo` symbol index, REST depth snapshot + weight accounting, WS depth/trade/aggTrade/bookTicker/markPrice parsing, `U`/`u`/`pu` synchroniser with gap recovery and resnapshot, reconnect, Criterion bench |
| `quant-hyperliquid` (P2) | Hyperliquid **public** market data: `/info` metadata, WS `l2Book` full-snapshot replacement, `trades`, `activeAssetCtx`, subscribe envelope, ping/pong heartbeat, error-frame reconnect/resubscribe, REST `/info` client, HIP-3 naming TODO, Criterion bench |
| `apps/market-gateway` (P2, IPC in P4) | CLI for public market data (live or fixture replay), JSON summary to stdout, logs to stderr; static audit test proves no credentials/signing/trading endpoints; optional `--ipc-transport ring|shm|uds` output to `quant-ipc` |
| `quant-ipc` (P3) | IPC transport layer: 28-byte wire frame + MessagePack `EventEnvelope` codec, `Transport`/`TransportPublisher`/`TransportSubscriber` traits, in-process SPSC ring (`rtrb`), cross-process shared memory (`iceoryx2 0.11`), UDS fallback, explicit drop/gap accounting, `SignalGate` for gap/connection/transport-gap signal suppression, `TransportMetrics`, Criterion benchmarks, integration tests |
| `apps/ipc-bench` (P3) | Benchmark CLI for `ring`/`shm`/`uds`: two-process orchestration, JSON reports with throughput, P50/P95/P99/P99.9 latency, RSS, drops/gaps; double-process integration tests |
| `quant-storage` (P4) | Parquet data foundation: raw `EventEnvelope` JSON layer + standardized tables (`orderbook_snapshots`, `orderbook_snapshot_levels`, `orderbook_deltas`, `orderbook_delta_levels`, `trades`, `funding`, `candles`, `open_interest`, `liquidations`, `instrument_metadata`, `connection_state`, `gaps`), hive partitions `venue/market_type/symbol/date/hour`, deterministic `event_id` dedup, schema evolution, Arrow reader and DuckDB query engine, Criterion bench |
| `apps/storage-sink` (P4) | CLI consuming `shm`/`uds` IPC events and writing raw + standardized Parquet through `quant-storage`, JSON summary, ready-file/events/done-file stop rules, double-process e2e tests |
| `quant-features` (P5) | Incremental order-flow feature engine: 14 microstructure/derivatives features (`ofi`, `multi_level_ofi`, `obi`, `depth_imbalance`, `microprice`, `spread`, `cvd`, `cvd_delta`, `trade_imbalance`, `realized_vol`, `slope`, `liquidity_withdrawal`, `cross_venue_lead_lag`, `funding_zscore`, `oi_delta`/`oi_delta_pct`) over 9 bar intervals `100ms`–`15m`; exact `Decimal` math, gap-safe book state, offline batch == online incremental, no look-ahead, PyO3 bindings, Criterion bench, CLI example |
| `quant-backtest` (P6) | Deterministic event-driven backtest engine over `EventEnvelope`: canonical clock + per-venue clock offsets, global/venue/symbol latency and order TTL, L2 book-walking market orders and resting limit queue position / partial fills / candle-range & trade-print triggers, IOC/FOK/GTC, reduce-only, precision/min-notional, decision-level risk gates with auditable `OrderReport` rejections, maker/taker fees, fallback slippage, contract multiplier, UTC-aligned perpetual funding (rate history + cap), optional `Margin` ledger with initial-margin admission and forced liquidation, cross-venue two-leg latency/`pair_id`, PnL/risk metrics and a deterministic 128-bit FNV-1a replay hash; CLI example, Criterion bench, golden fixture |

Later phases add `quant-oms`, `quant-ems`, `quant-risk`,
`quant-metrics`, and further apps — see `docs/RUST_MIGRATION_PLAN.md`.

## Design invariants

1. **Exact decimals only.** `Price`, `Quantity`, and `Money` wrap
   `rust_decimal::Decimal`. There is no `f64` constructor; the PyO3 boundary
   explicitly rejects Python `float` and accepts `Decimal`/`str`/`int` via
   decimal string round-trips.
2. **No ms/ns confusion.** Python `core.timestamp.Timestamp` is epoch
   milliseconds. `TimestampNs` widens ms to ns exactly (`x 1_000_000`), and
   `epoch_ms()` refuses sub-millisecond values instead of truncating.
3. **Four time bases.** `EventEnvelope` and timestamped event payloads keep
   `exchange_ts_ns`, `receive_ts_ns`, `processing_ts_ns`, and process-relative
   `monotonic_ns` separate; `Candle` also carries domain `open_time`/`close_time`
   and `GapEvent` carries `detected_at` (envelope timestamps hold the four bases
   when wrapped for IPC).
4. **Gap safety.** On any sequence gap (`U > last + 1`, bad `pu`, or missing
   baseline snapshot), `L2OrderBook` emits a `GapEvent` and invalidates itself.
   `is_usable()` becomes `false`, `mid_price()`/`spread()` return `None`, and
   deltas are rejected until a fresh snapshot restores a known sequence.
   P2 adds explicit per-venue sequence policies (`SequencePolicy::BinanceUsdm`
   with `pu` chaining, `SequencePolicy::BinanceSpot` with strict `U == prev u + 1`
   contiguity, `SequencePolicy::HyperliquidSnapshotOnly` where every message is a
   full replacement and deltas are rejected).
5. **Placeholder provenance.** `RiskParamSource` marks placeholder risk
   parameters explicitly so they cannot be mistaken for venue-verified values.
6. **Validated mutation boundaries.** `OrderBookSnapshot`, `OrderBookDelta`,
   `MarketEvent`, and `EventEnvelope` expose `validate()`; `L2OrderBook` and the
   PyO3 `from_json` constructors run validation before mutating state.

## P2 public market-data gateway

Scope is **public market data only**: no API keys, no request signing, no order
or account endpoints (enforced by `apps/market-gateway/tests/public_only_audit.rs`).

- **Binance USD-M**: open WS -> buffer depth deltas -> REST depth snapshot ->
  drop `u <= lastUpdateId` -> first event must satisfy `U <= lastUpdateId+1 <= u`
  -> later events must chain `pu == previous u`; on any break emit `GapEvent`,
  invalidate the book, and resnapshot (rate-limited + backoff). Trades map to
  `TradeTick` (`m=true` is buyer-maker => sell aggressor), markPrice to
  `FundingEvent` (`is_settled=false`).
- **Hyperliquid**: `{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}`;
  each `l2Book` message is a full snapshot replacement; `trades` data is an array;
  `activeAssetCtx` maps to a funding update; client ping every interval expects
  `{"channel":"pong"}`; `error` channel messages are counted and treated as a rejected
  subscription (the connection is re-established and subscriptions are re-sent).
- **Shared**: bounded queue with drop metrics, exponential backoff with integer
  jitter, weight token bucket with HTTP 429/418 `Retry-After` penalty, and
  heartbeat/staleness supervision that reconnects and emits `ConnectionStateEvent`.
- **Fixtures**: real public recordings in `fixtures/p2/` (see
  `fixtures/p2/README.md`), including a mid-stream REST depth snapshot aligned
  with the recorded `depthUpdate` chain (`sync_alignment` in `binance_usdm/meta.json`).
  Binance WS uses the post-2026-04-23 routed endpoints: `/public` for
  `depth@100ms` + `bookTicker` and `/market` for `aggTrade` + `markPrice@1s`
  (the legacy unrouted `/stream` URL only delivers the Public group); see
  `fixtures/p2/README.md` and `docs/p2/EXCHANGE_API_VERIFICATION.md`.

```bash
# Replay recorded fixtures through the CLI (no network)
cargo run --manifest-path rust/Cargo.toml -p market-gateway -- \
  --venue binance-usdm --fixture-dir fixtures/p2/binance_usdm --queue-capacity 4096
cargo run --manifest-path rust/Cargo.toml -p market-gateway -- \
  --venue hyperliquid --fixture-dir fixtures/p2/hyperliquid

# Live public market data for 30 seconds (still no credentials)
cargo run --manifest-path rust/Cargo.toml -p market-gateway -- \
  --venue hyperliquid --symbols BTC --duration-secs 30
```

## P3 IPC transport (`quant-ipc` + `ipc-bench`)

Scope is **local IPC only**: no network sockets, no credentials, no trading paths.
See `docs/p3/DESIGN.md` for the wire format, semantics and limitations, and
`docs/p3/BENCH.md` for recorded measurements.

- **Three backends behind one trait**: `RingTransport` (in-process bounded SPSC,
  zero-copy move, `bytes_* = 0`), `ShmTransport` (`iceoryx2 0.11`
  `publish_subscribe::<[u8]>`, one publisher/one subscriber, subscriber must be
  created first), `UdsTransport` (Unix domain socket fallback: subscriber
  `bind`s, publisher `connect`s, single connection, `flush()` before exit).
- **Wire frame**: 28-byte little-endian header (`QIPC`, version 1, kind,
  transport sequence starting at 1, send Unix-ns, payload length) + MessagePack
  `EventEnvelope` (`rmp-serde`; postcard is unsupported because
  `rust_decimal::Decimal` requires `deserialize_any`). Encode and decode both
  call `EventEnvelope::validate()`.
- **No silent drops**: a queue-full publish returns
  `Ok(PublishOutcome::Dropped(DropReason::QueueFull))` after consuming its
  transport sequence; the producer increments `dropped`; the consumer's
  `SequenceTracker` reports `missing_before > 0` and accumulates
  `transport_gaps`/`missing_events` on the next delivered frame. Validation or
  encoding failures return `Err` without consuming a sequence number.
- **`SignalGate`**: consumer-side state machine that suppresses signals per
  symbol on `GapEvent` until a snapshot (`is_snapshot = true`) restores it, on
  `ConnectionStateEvent` (global or per symbol), and globally on observed
  transport gaps until the caller explicitly confirms resync via
  `resume_after_resync()`. `SignalGateConfig::strict()` adds fail-closed
  behaviour before the first `Connected`.

```bash
# In-process ring
cargo run --release --manifest-path rust/Cargo.toml -p ipc-bench -- \
  run --transport ring --payload trade --events 100000 --capacity 1024 --max-frame-bytes 65536

# Cross-process shared memory (spawns consumer then producer)
cargo run --release --manifest-path rust/Cargo.toml -p ipc-bench -- \
  run --transport shm --payload trade --events 20000 --capacity 1024 --max-frame-bytes 65536

# Cross-process UDS fallback
cargo run --release --manifest-path rust/Cargo.toml -p ipc-bench -- \
  run --transport uds --payload trade --events 20000 --capacity 32768 --max-frame-bytes 65536

# Criterion benches (ring roundtrip, codec, SignalGate)
cargo bench --manifest-path rust/Cargo.toml -p quant-ipc --bench ipc_bench
cargo bench --manifest-path rust/Cargo.toml -p quant-storage --bench storage_bench
cargo bench --manifest-path rust/Cargo.toml -p quant-features --bench feature_bench
cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench
```

## P4 data foundation (`quant-storage` + `storage-sink` + gateway IPC)

Scope is **local IPC + local Parquet files only**: no network listeners, no
credentials, no trading paths. See `docs/p4/DESIGN.md` for schema, partitioning,
dedup/evolution semantics and `docs/p4/BENCH.md` for measurements.

- **Gateway -> IPC**: `market-gateway` accepts `--ipc-transport ring|shm|uds`,
  `--ipc-endpoint`, `--ipc-capacity`, `--ipc-max-frame-bytes`,
  `--ipc-ready-file`, `--ipc-ready-timeout-secs`, `--ipc-flush-timeout-secs`.
  Events that reach the local queue consumer are wrapped via
  `quant_ipc::envelope_from_event(seq, event)` and published; the JSON summary
  gains an optional `ipc` object (`published/dropped/publish_errors/...`), and
  ring mode drains internally and reports `received/missing_events/transport_gaps`.
- **`quant-events`** now also models `OpenInterestEvent`, `LiquidationEvent`,
  and `InstrumentMetadataEvent` (validated, serialized, golden-test friendly).
- **`quant-storage`**: every `EventEnvelope` is validated, assigned a
  deterministic `event_id` (local receive/processing/monotonic clocks excluded),
  deduplicated across batches and store reopens, and written to:
  - `raw/venue=.../market_type=.../symbol=BASE-QUOTE/date=YYYY-MM-DD/hour=HH/part-*.parquet`
    with `event_id, schema_version, kind, envelope_json`;
  - `standardized/<table>/...` with the same hive partitions and typed columns
    (`Decimal128(38,18)` for prices/quantities/rates, `timestamp_ms` +
    nanosecond bases, `event_id`, `envelope_sequence`, `native_symbol`).
  `trades` demonstrates schema evolution (v1 without `trade_id` reads as null;
  future versions are rejected). `DuckDbEngine` and Python `DuckDBQueryEngine`
  can both query the layout with `read_parquet(..., hive_partitioning=true)`.
- **`storage-sink`**: consumes `shm`/`uds` IPC events and writes them through
  `quant-storage`, printing one JSON summary line to stdout.

```bash
# Gateway fixture replay over UDS into storage-sink (consumer first)
cargo run --release --manifest-path rust/Cargo.toml -p storage-sink -- \
  --transport uds --endpoint /tmp/qipc_demo.sock --root /tmp/p4_out \
  --ready-file /tmp/qipc_ready --events 330 --timeout-secs 20 &
cargo run --release --manifest-path rust/Cargo.toml -p market-gateway -- \
  --venue binance-usdm --fixture-dir fixtures/p2/binance_usdm \
  --ipc-transport uds --ipc-endpoint /tmp/qipc_demo.sock \
  --ipc-capacity 4096 --ipc-max-frame-bytes 131072

# Ingest the committed P4 sample and query with Python DuckDB
cargo run --manifest-path rust/Cargo.toml -p quant-storage --example ingest -- \
  --input fixtures/p4/sample_events.jsonl --root /tmp/p4_sample
uv run pytest tests/test_rust_parquet_interop.py -q
```

## P5 order-flow features (`quant-features`)

Scope is **offline feature computation only**: no network access, no credentials,
no trading paths. See `docs/p5/DESIGN.md` for formulas, state machine and
semantics, `docs/p5/BENCH.md` for measurements, and `docs/p5/TODO.md` for open
items.

- **Engine**: `FeatureEngine::new(FeatureConfig)` consumes validated
  `EventEnvelope`s via `on_envelope` (returns the bars whose exclusive close
  boundary has passed before the event is applied) and `finish()` (flushes open
  bars); `on_envelopes`, `on_envelope_json`, `on_envelopes_json`, and
  `compute_batch`/`compute_batch_json` share the same engine so offline batch
  and online incremental bars are bit-identical.
- **Features** (`FeatureValues`, all exact `Decimal`): `ofi`, `multi_level_ofi`
  (Cont–Kukanov–Stoikov, top `depth_levels` levels), `obi`, `depth_imbalance`,
  `microprice`, `spread`, `mid_price`, `cvd`, `cvd_delta`, `trade_imbalance`,
  `realized_vol`, `slope`, `liquidity_withdrawal`, `cross_venue_lead_lag`
  (rolling lagged Pearson on configured leader→follower pairs),
  `funding_zscore`, `oi_delta`, `oi_delta_pct`, plus `last_trade_price`,
  `trade_count`, `volume`, `book_usable`.
- **Intervals**: `100ms`, `250ms`, `500ms`, `1s`, `5s`, `15s`, `1m`, `5m`, `15m`
  (UTC epoch-ns aligned, left-closed/right-open bars, no empty-bar synthesis).
- **Safety semantics**: out-of-order effective timestamps are rejected
  (`OutOfOrderTimestamp`); a sequence gap or explicit `GapEvent` suspends
  book-derived features (`book_usable=false`, book features zero) until a fresh
  snapshot; snapshot-only venues need a per-symbol `HyperliquidSnapshotOnly`
  policy; bars are emitted deterministically sorted by `(window_close_ns, symbol)`.
- **Cross-venue**: `CrossVenuePair { leader, follower }` + `cross_venue_window`
  (default 20) and `cross_venue_lag` (default 1, must be < window). Bars are
  matched by bucket index; missing bars are skipped (no forward fill).
- **PyO3**: `crypto_quant_core.PyFeatureEngine`, `PyFeatureBar`,
  `PyFeatureValues`, `PyFeatureInterval`, `compute_features_batch_json`,
  `feature_intervals`; decimals cross as exact strings; `ValueError` subclasses
  for invalid config/interval/out-of-order events.

```bash
# CLI example over the committed sorted P5 sample (13 events, 2 venues)
cargo run --release --manifest-path rust/Cargo.toml -p quant-features --example features -- \
  --input fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5

# Rust tests and Criterion bench
cargo test --manifest-path rust/Cargo.toml -p quant-features
cargo bench --manifest-path rust/Cargo.toml -p quant-features --bench feature_bench -- --warm-up-time 1 --measurement-time 2

# Python parity tests
uv run --no-sync maturin develop --manifest-path rust/crates/quant-py/Cargo.toml
uv run --no-sync pytest tests/test_rust_features.py -q
```

## P6 event-driven backtest (`quant-backtest`)

Scope is **offline simulation and accounting only**: it replays versioned
`EventEnvelope` streams (candle, trade, funding, L2 book, gap, liquidation, ...) and
never connects to a venue, reads credentials, submits orders or touches real funds.
It does **not** claim or measure strategy profitability. See `docs/p6/DESIGN.md` for
the execution order, matching/funding/margin semantics, metrics, replay hash,
Python baseline comparison and the §8 self-built-vs-NautilusTrader/HftBacktest
comparison; `docs/p6/BENCH.md` for measurements; `docs/p6/TODO.md` for open items;
`rust/crates/quant-backtest/README.md` for the crate API.

- **Engine**: `BacktestEngine::new(config, contracts, Box<dyn Strategy>)`,
  `with_default_strategy`, `process_event` / `process_envelope` (zero-copy) /
  `process_events`, `run(self, events)`, `finish()`, `portfolio_snapshot()`,
  `estimated_liquidation_price(&symbol)`. Events must be non-decreasing in canonical
  time (`OutOfOrderTimestamp` otherwise); every strategy error becomes a warning,
  every order request ends with a terminal `OrderReport`; `Strategy::on_event` gives
  raw-envelope access (defaulting to `on_market`).
- **Execution**: market orders walk a usable L2 book or fall back to
  `fallback_slippage_bps`; limit orders cross the book when marketable, otherwise
  rest with a `queue_ahead` position consumed by candle-range touches, trade prints
  and book snapshot/delta updates; supports partial fills, GTC/IOC/FOK, stop-market /
  stop-limit conditional orders (`OrderRequest.stop_price`, GTC, triggered by candle
  high/low or trade price), `StrategyAction::Cancel` (`strategy_cancel`), reduce-only,
  TTL expiry (from trigger for stops), precision/min-notional, `trading_halted` /
  `daily_loss_limit` / `max_orders_per_decision` / `max_order_notional` /
  `max_total_notional`.
- **Costs/accounting**: maker/taker fees, contract multiplier, weighted-average
  position ledger, UTC-aligned funding boundaries (`interval_hours`, rate history or
  `assumed_funding_rate`, `funding_rate_cap`), Cash ledger matching the Python
  `backtest.engine` baseline; optional Margin ledger (leverage admission,
  mark-to-market equity, partial/full maintenance-margin liquidation with liquidation
  fee and analytic liquidation-price estimate, funding reduces available margin).
- **Data & strategy integrations**: `Scenario::with_storage_events` /
  `load_storage_envelopes` replay the `quant-storage` raw Parquet layer (with
  `QueryFilter`, `event_id` dedup and canonical-time sort); `FeatureMomentumStrategy`
  + `StrategySpec::FeatureMomentum` (feature `features`) drives orders from
  `quant-features` bars; `quant-py` exposes `run_backtest_scenario_json` and
  `backtest_replay_hash` to Python.
- **Cross-venue**: per-venue latency + clock offsets and `pair_id` links for
  two-legged scenarios with independent leg delays.
- **Metrics & replay hash**: Python-compatible `total_return_pct`,
  `max_drawdown_pct`, `sharpe_ratio`, `win_rate_pct`, `profit_factor`,
  `num_trades`, `num_bars` plus exact PnL/fee/funding/activity attribution; 128-bit
  FNV-1a `replay_hash` (domain `quant-backtest-v1`) is identical across chunked,
  repeated and storage-loaded replays; `--expect-hash` mismatch returns
  `HashMismatch` and a non-zero exit code; `record_equity_curve=false` skips
  per-event equity points (~24% faster event loop).

```bash
# CLI example over the committed P6 golden fixture (5 events; hash checked)
cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl \
  --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8

# Storage replay via the dedicated binary (P4 committed multi-venue sample; see
# fixtures/p6/README.md for the golden-event temp-store reproduction path)
cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --bin quant-backtest -- \
  --scenario fixtures/p6/scenario.json --storage-root fixtures/p4/parquet_sample \
  --venue binance --symbol BTC-USDT \
  --expect-hash eccf971960793ffce22fa108ee75ece8

# Rust tests (quant-backtest 76; workspace 414), soak, 6-item Criterion bench + gate
cargo test --manifest-path rust/Cargo.toml -p quant-backtest
cargo test --manifest-path rust/Cargo.toml -p quant-backtest --no-default-features
cargo build --release --manifest-path rust/Cargo.toml -p quant-backtest --no-default-features --example soak
rust/target/release/examples/soak --events 500000 --symbols 1 --orders-every 250 --no-curve
cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2
python3 rust/scripts/bench_gate.py

# Python baseline comparison (4) + PyO3 bindings (6)
uv run --no-sync pytest tests/test_rust_backtest_interop.py tests/test_rust_backtest_pyo3.py -q
```

## Build and test

```bash
# Rust gates
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
cargo audit --file rust/Cargo.lock

# Real Criterion measurements (writes target/criterion/)
cargo bench --manifest-path rust/Cargo.toml -p quant-orderbook
cargo bench --manifest-path rust/Cargo.toml -p quant-ipc --bench ipc_bench
cargo bench --manifest-path rust/Cargo.toml -p quant-storage --bench storage_bench
cargo bench --manifest-path rust/Cargo.toml -p quant-features --bench feature_bench
cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench

# Python extension and cross-language parity
uv sync --extra dev
uv run maturin develop --manifest-path rust/crates/quant-py/Cargo.toml
uv run pytest tests/ -v
uv run mypy .
```

## Usage example (Python)

```python
from decimal import Decimal
import crypto_quant_core as qc

qc.init_logging("warn")
symbol = qc.PyInstrumentId("binance", "BTC", "USDT", qc.PyMarketType.LinearPerpetual, "BTCUSDT")
ts = qc.PyEventTimestamps.from_exchange_ms(1_700_000_000_000)

book = qc.PyL2OrderBook(symbol)
book.apply_snapshot(qc.PyOrderBookSnapshot(
    symbol, ts,
    [qc.PyOrderBookLevel("60000.00", "1.5")],
    [qc.PyOrderBookLevel("60000.10", "2.0")],
    sequence=100,
))
delta = qc.PyOrderBookDelta(
    symbol, ts,
    [qc.PyOrderBookLevel("60000.00", "0")],  # remove level
    [],
    first_update_id=101, last_update_id=101, prev_update_id=100,
)
assert book.apply_delta(delta) == "applied"
assert book.mid_price() is None  # one-sided book -> no valid signal

rule = qc.PyPrecisionRule(Decimal("0.01"))
assert rule.round_down(Decimal("1.239")) == "1.23"
```

## Cross-language golden fixtures

`fixtures/p1_core_golden.json` is generated from the Python `core/` models by
`scripts/generate_p1_golden_fixtures.py`. It is consumed by both
`rust/crates/quant-core/tests/golden_parity.rs` and
`tests/test_rust_core_parity.py`, so Python and Rust must agree field by field.

## Safety scope

P1 is offline infrastructure only: no exchange network connections, no order
submission, no credentials, and no live trading paths. P2 adds **public market
data only** (no API keys, signing, or order endpoints; enforced by
`apps/market-gateway/tests/public_only_audit.rs`). P3 adds **local IPC only**
(ring/shared memory/Unix domain sockets; no network sockets, no credentials, no
trading paths). P4 adds **local Parquet storage and local IPC sink only**
(no network listeners, no credentials, no trading paths). P5 adds **offline
in-memory feature computation only** (no network access, no persistence, no
credentials, no trading paths). P6 adds **offline event-driven simulation and
accounting only** (no network access, no credentials, no order submission, no real
funds; outputs are simulation statistics, not claims of strategy profitability).
Real trading remains out of scope for all phases.
