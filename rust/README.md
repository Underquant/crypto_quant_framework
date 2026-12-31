# Rust Quant Engine (P1 + P2)

Incremental Rust core for `crypto_quant_framework`. This workspace does **not**
replace any Python module; it exposes a compiled extension `crypto_quant_core`
through PyO3 so the Python research/control layer can share exact numeric and
event-book primitives with future high-performance Rust pipelines.

## Workspace layout (P1)

| Crate | Responsibility |
| --- | --- |
| `quant-core` | `InstrumentId`, `VenueId`, `MarketType`, `ContractSpec`, `Price`, `Quantity`, `Money`, `TimestampNs` + `EventTimestamps`, `PrecisionRule`/`PrecisionSpec`, `Order` state machine, `QuantError` |
| `quant-events` | `EventEnvelope` (schema version + stream sequence), `MarketEvent`, `OrderBookSnapshot`, `OrderBookDelta`, `TradeTick`, `FundingEvent`, `Candle`, `ConnectionStateEvent`, `GapEvent` |
| `quant-orderbook` | `SequenceValidator` (Binance `U`/`u`/`pu`), `L2OrderBook` reconstruction, snapshot recovery, gap invalidation, Criterion benchmarks |
| `quant-py` | PyO3 bindings exposed as `crypto_quant_core` via maturin |
| `quant-gateway` (P2) | Shared gateway infrastructure: validated config, bounded drop-counting event queue, integer exponential backoff, weight token bucket with 429 penalty, connection/heartbeat state machine, loopback `testkit` mock WS/HTTP servers |
| `quant-binance` (P2) | Binance USD-M Futures **public** market data: `exchangeInfo` symbol index, REST depth snapshot + weight accounting, WS depth/trade/aggTrade/bookTicker/markPrice parsing, `U`/`u`/`pu` synchroniser with gap recovery and resnapshot, reconnect, Criterion bench |
| `quant-hyperliquid` (P2) | Hyperliquid **public** market data: `/info` metadata, WS `l2Book` full-snapshot replacement, `trades`, `activeAssetCtx`, subscribe envelope, ping/pong heartbeat, error-frame reconnect/resubscribe, REST `/info` client, HIP-3 naming TODO, Criterion bench |
| `apps/market-gateway` (P2) | CLI for public market data (live or fixture replay), JSON summary to stdout, logs to stderr; static audit test proves no credentials/signing/trading endpoints |

Later phases add `quant-ipc`, `quant-storage`, `quant-features`,
`quant-backtest`, `quant-oms`, `quant-ems`, `quant-risk`, `quant-metrics`, and
further apps — see `docs/RUST_MIGRATION_PLAN.md`.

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

## Build and test

```bash
# Rust gates
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
cargo audit --file rust/Cargo.lock

# Real Criterion measurements (writes target/criterion/)
cargo bench --manifest-path rust/Cargo.toml -p quant-orderbook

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
submission, no credentials, and no live trading paths.
