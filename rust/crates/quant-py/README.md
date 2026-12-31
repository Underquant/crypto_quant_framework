# quant-py (`crypto_quant_core`)

PyO3/maturin binding exposing `quant-core`, `quant-events`, `quant-orderbook`,
and (P5) `quant-features` to the existing Python framework. Python `float` is
rejected at the decimal boundary; exact decimals cross as `Decimal`/`str`/`int`
only.

## Error mapping

Exceptions from `exchange_interface.errors` (`ExchangeError`, `NetworkError`,
`AuthenticationError`, `RateLimitError`, `InsufficientBalanceError`,
`OrderNotFoundError`, `InvalidSymbolError`, `InvalidOrderParamsError`,
`ExchangeTimeoutError`) and `core.order.InvalidOrderTransitionError` are the
**same Python classes** re-exported on `crypto_quant_core`, so existing `except`
clauses catch Rust-originated errors. `SequenceGapError` and
`SnapshotRequiredError` are dedicated subclasses of the native `ExchangeError`.

Core invariant errors subclass Python built-ins: `InvalidDecimalError`,
`InvalidPrecisionError`, `InvalidTimestampError`, `SubMillisecondPrecisionError`,
`InvalidContractSpecError`, `InvalidEventError` and `UnsupportedSchemaVersionError`
subclass `ValueError`; `SerializationError` subclasses `RuntimeError` and
`QuantArithmeticError` subclasses `ArithmeticError`.

## Symbol round-trip

`PyInstrumentId.from_symbol()` / `.symbol()` (alias `.to_symbol()`) convert
losslessly to/from `core.symbol.Symbol`, preserving uppercase `exchange`
(e.g. `BINANCE`) and `native_symbol` (e.g. `BTC-USD-PERP`). At the Python
boundary `VenueId::from_boundary` allows uppercase ASCII letters while still
rejecting empty strings, `:`/`/` delimiters and control characters. `VenueId::new`
and `InstrumentId::from_str` remain strict lowercase for Rust canonical strings;
note `InstrumentId::from_str` synthesizes `native_symbol` as `{base}{quote}`.

## Timestamps

`PyTimestampNs.epoch_ns` is authoritative; `epoch_ms()` raises
`SubMillisecondPrecisionError` instead of truncating, and
`has_submillisecond_precision` / `PyEventTimestamps.submillisecond_bases`
explicitly mark sub-ms values. `NS_PER_MS = 1_000_000` is exposed for
`ms → ns` widening. `PyEventTimestamps` keeps four distinct bases and validates
in `new`, `from_bases`, `from_exchange_ms`, and `capture_without_exchange_ts`;
`from_exchange_ms` accepts explicit `receive_ts_ns`, `processing_ts_ns`, and
`monotonic_ns` instead of aliasing receive onto processing.

## Events and validation

`PyOrderBookLevel`, `PyOrderBookSnapshot`, `PyOrderBookDelta`, `PyTradeTick`,
`PyFundingEvent`, `PyCandle`, `PyConnectionStateEvent`, `PyGapEvent`,
`PyL2OrderBook`, and `PySequenceValidator` support construction and field
getters. `PyOrder` constructor parameters follow `core.order.Order`'s 15-field
order; `PyFundingEvent.is_settled` and `PyCandle.is_closed` default to `True`
matching Python; `PyOrderBookDelta` accepts optional `purge` (default `False`).

Event structs with `to_json` also provide `from_json`; every `from_json` runs
domain validation (timestamp/symbol invariants, positive prices, non-negative
delta quantities, sorted strictly positive snapshots with `is_snapshot=True`).
`PyL2OrderBook` re-validates snapshots/deltas on apply and refuses to use a book
without a known sequence baseline. Enum classes expose both PascalCase variants
and `SCREAMING_SNAKE_CASE` aliases matching Python enums.

## Feature engine (P5)

`PyFeatureInterval`, `PyFeatureValues`, `PyFeatureBar`, `PyFeatureEngine`,
`compute_features_batch_json(envelopes_json, interval, *, ...)` and
`feature_intervals()` expose `quant-features`.

- `PyFeatureInterval.parse("1s")` / `.all()` return the 9 supported intervals
  (`100ms`, `250ms`, `500ms`, `1s`, `5s`, `15s`, `1m`, `5m`, `15m`); aliases
  `1sec`/`1000ms` parse to `1s`. Invalid labels raise `ValueError`.
- `PyFeatureEngine(interval, *, depth_levels=5, funding_window=30,
  cross_venue_window=20, cross_venue_lag=1, cross_venue_pairs=None,
  symbol_policies=None)` accepts `cross_venue_pairs` as
  `[(leader_id, follower_id), ...]` and `symbol_policies` as
  `[(instrument_id, policy_name), ...]` where policy names are
  `binance_usdm` (`binance-usdm`), `binance_spot` (`binance-spot`),
  `hyperliquid_snapshot_only` (`snapshot_only`), or `binance_legacy`
  (`legacy`), case-insensitively. Config validation errors raise `ValueError`.
- Methods: `on_event_json(json_str)`, `on_events_json(json_array_str)`,
  `finish()`, `reset()`; getters `interval`, `depth_levels`, `funding_window`,
  `cross_venue_window`, `cross_venue_lag`, `last_ts_ns`.
- `PyFeatureBar` / `PyFeatureValues` expose every field as exact decimal
  `str` (plus `trade_count: int`, `book_usable: bool`) and `to_dict()`; `symbol`
  is the canonical symbol string; `interval` is a `PyFeatureInterval`.
- Error mapping: invalid config/interval -> `ValueError`; out-of-order event
  timestamp -> `InvalidEventError` (a `ValueError`); invalid envelope JSON ->
  `SerializationError` (`RuntimeError`); arithmetic failure ->
  `QuantArithmeticError` (`ArithmeticError`); domain event errors map through
  the existing envelope mapping.
- `compute_features_batch_json` returns the same bars as feeding each line
  through `on_event_json` + `finish()`, and the same as the Rust
  `compute_batch_json` helper.

See `tests/test_rust_features.py` for exact-value parity tests (online vs
batch vs Rust helper), fixture replay, error mapping and `reset()`.

Build with `uv run maturin develop --manifest-path rust/crates/quant-py/Cargo.toml`.
Type stubs: `../../../stubs/crypto_quant_core.pyi`.
