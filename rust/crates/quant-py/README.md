# quant-py (`crypto_quant_core`)

PyO3/maturin binding exposing `quant-core`, `quant-events`, and `quant-orderbook`
to the existing Python framework. Python `float` is rejected at the decimal
boundary; exact decimals cross as `Decimal`/`str`/`int` only.

## Error mapping

Every `QuantError` variant maps to a named Python exception; the
`exchange_interface/errors.py` hierarchy is registered verbatim:
`ExchangeError` → `NetworkError` / `AuthenticationError` / `RateLimitError` /
`InsufficientBalanceError` / `OrderNotFoundError` / `InvalidSymbolError` /
`InvalidOrderParamsError`, plus `ExchangeTimeoutError(NetworkError)`.
Core invariant errors subclass `ValueError` (`InvalidDecimalError`,
`InvalidPrecisionError`, `InvalidTimestampError`, `SubMillisecondPrecisionError`,
`InvalidContractSpecError`, `InvalidEventError`,
`UnsupportedSchemaVersionError`), `RuntimeError` (`SerializationError`),
`ArithmeticError` (`QuantArithmeticError`), or `Exception`
(`InvalidOrderTransitionError`), preserving legacy `except` handlers.
`SequenceGapError` and `SnapshotRequiredError` derive from `ExchangeError`.

## Symbol round-trip

`PyInstrumentId.from_symbol()` / `.symbol()` (alias `.to_symbol()`) convert
losslessly to/from `core.symbol.Symbol`, preserving uppercase `exchange`
(e.g. `BINANCE`) and `native_symbol` (e.g. `BTC-USD-PERP`). Venue case checks
are relaxed only at the PyO3 boundary via `VenueId`'s transparent `Deserialize`;
`quant-core::VenueId::new` remains strict.

## Timestamps

`PyTimestampNs.epoch_ns` is authoritative; `epoch_ms()` raises
`SubMillisecondPrecisionError` instead of truncating, and
`has_submillisecond_precision` / `PyEventTimestamps.submillisecond_bases`
explicitly mark sub-ms values. `NS_PER_MS = 1_000_000` is exposed for
`ms → ns` widening. `PyEventTimestamps` keeps four distinct bases and validates
in `new`, `from_bases`, `from_exchange_ms`, and `capture_without_exchange_ts`;
`from_exchange_ms` accepts explicit `receive_ts_ns`, `processing_ts_ns`, and
`monotonic_ns` instead of aliasing receive onto processing.

## Events

`PyOrderBookLevel`, `PyOrderBookSnapshot`, `PyOrderBookDelta`, `PyTradeTick`,
`PyFundingEvent`, `PyCandle`, `PyConnectionStateEvent`, `PyGapEvent`,
`PyL2OrderBook`, and `PySequenceValidator` support construction, field getters,
and JSON round-trip where the Rust type derives `Serialize`/`Deserialize`.
Enum classes expose both PascalCase variants and `SCREAMING_SNAKE_CASE` aliases
matching Python enums.

Build with `uv run maturin develop --manifest-path rust/crates/quant-py/Cargo.toml`.
Type stubs: `../../../stubs/crypto_quant_core.pyi`.
