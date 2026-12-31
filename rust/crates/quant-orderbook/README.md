# quant-orderbook

`SequenceValidator` and `L2OrderBook` reconstruct L2 books from a REST/WS
snapshot plus ordered deltas. Duplicate or stale deltas are ignored; gaps
(`U > last + 1`, `pu` mismatch, or missing snapshot baseline) produce a
`GapEvent` and invalidate the book until a fresh snapshot restores a known
sequence. `mid_price()` and `spread()` return `None` while invalidated.

Run real Criterion measurements with `cargo bench -p quant-orderbook`.
