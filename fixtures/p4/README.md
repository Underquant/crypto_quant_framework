# P4 storage fixtures

`sample_events.jsonl` contains 13 `quant_events::EventEnvelope` records (one JSON
object per line) covering every market event kind stored by `quant-storage`:

- `TradeTick` (2 Binance BTCUSDT records on 2023-11-14 22:13 UTC and
  2023-11-15 00:00 UTC, plus 1 Hyperliquid BTC record)
- `OrderBookSnapshot` (2 levels per side)
- `OrderBookDelta` (1 bid update, 1 ask removal)
- `FundingEvent`, `Candle`, `Gap`
- `ConnectionState` (global `symbol: null` and per-symbol degraded)
- `OpenInterest`, `Liquidation`, `InstrumentMetadata`

The JSONL is consumed by:
- `rust/crates/quant-storage/examples/ingest.rs` to produce the committed
  Parquet sample under `fixtures/p4/parquet_sample/` (regenerated with the
  command in `docs/p4/DESIGN.md`);
- `tests/test_rust_parquet_interop.py`, which reads the committed Parquet
  sample through `duckdb` and verifies that the Rust-written Arrow/Parquet
  layout (hive partitions, Decimal128 columns, raw layer JSON) is readable by
  the existing Python storage/query stack.

Timestamps: `1700000000000000000` ns = `2023-11-14T22:13:20Z`;
`1700006400000000000` ns = `2023-11-15T00:00:00Z`.
