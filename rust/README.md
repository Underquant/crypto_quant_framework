# Rust Quant Core (P1)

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

Later phases add `quant-binance`, `quant-hyperliquid`, `quant-ipc`,
`quant-storage`, `quant-features`, `quant-backtest`, `quant-oms`, `quant-ems`,
`quant-risk`, `quant-metrics`, and apps — see `docs/RUST_MIGRATION_PLAN.md`.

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
5. **Placeholder provenance.** `RiskParamSource` marks placeholder risk
   parameters explicitly so they cannot be mistaken for venue-verified values.
6. **Validated mutation boundaries.** `OrderBookSnapshot`, `OrderBookDelta`,
   `MarketEvent`, and `EventEnvelope` expose `validate()`; `L2OrderBook` and the
   PyO3 `from_json` constructors run validation before mutating state.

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
