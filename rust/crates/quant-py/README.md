# quant-py (`crypto_quant_core`)

PyO3/maturin binding exposing `quant-core`, `quant-events`, and `quant-orderbook`
to the existing Python framework. Python `float` is rejected at the decimal
boundary; exact decimals cross as `Decimal`/`str`/`int` only.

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

Build with `uv run maturin develop --manifest-path rust/crates/quant-py/Cargo.toml`.
Type stubs: `../../../stubs/crypto_quant_core.pyi`.
