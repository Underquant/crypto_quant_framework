# quant-events

Versioned `EventEnvelope` (`schema_version` + stream sequence) and tagged
`MarketEvent`: `OrderBookSnapshot`, `OrderBookDelta` (Binance `U`/`u`/`pu`),
`TradeTick`, `FundingEvent`, `Candle`, `ConnectionStateEvent`, `GapEvent`,
`OpenInterestEvent`, `LiquidationEvent`, and `InstrumentMetadataEvent`.

Constructors validate timestamp bases, symbol fields, positive snapshot prices
and quantities, best-first sorted non-duplicate snapshot levels, positive delta
prices with non-negative delta quantities, and update id ranges (`U >= 1`,
`u >= U`). Snapshot values always have `is_snapshot=True`; set `purge` on a delta
via `with_purge` (or the PyO3 constructor argument). Open interest and its
optional notional cannot be negative; liquidation price/quantity must be
positive; instrument metadata requires non-empty `status`/`source` and positive
optional sizes/tick size (non-negative max leverage).

Serde `Deserialize` decodes raw fields without invoking constructors; callers
receiving untrusted JSON must call `validate()`. `EventEnvelope::validate()`
checks schema version, non-zero envelope sequence, envelope timestamps and
`payload.validate()`. PyO3 `from_json` methods and `L2OrderBook` apply methods
call validation automatically. Golden parity against Python-generated fixtures
lives in `tests/golden_events.rs` and exercises these real event types.

`GapEvent` sequence fields: for forward gaps `expected_sequence = last + 1` and
`received_sequence = U`; for `pu` mismatches `expected_sequence` is the last
applied `u` and `received_sequence` is the received `pu`.
