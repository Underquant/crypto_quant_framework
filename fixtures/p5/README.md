# P5 feature fixtures

`sample_events.jsonl` contains 13 `EventEnvelope` JSON lines derived from
`fixtures/p4/sample_events.jsonl`: the events are sorted by effective exchange
timestamp (the P4 file interleaves a next-day trade before a late same-day
connection-state event) and their envelope `sequence` numbers are renumbered
`1..=13`.

The stream covers every `MarketEvent` variant (snapshot, delta, trade, funding,
candle, connection state, gap, open interest, liquidation, instrument metadata)
and two venues (`binance`, `hyperliquid`), which makes it usable for the
`quant-features` example and Python binding demos:

```bash
cargo run --release -p quant-features --example features -- \
  --input fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5
```

`quant-features` requires non-decreasing effective timestamps; unsorted input
is rejected with `OutOfOrderTimestamp` rather than silently reordered.
