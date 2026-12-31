# quant-orderbook

`SequenceValidator` and `L2OrderBook` reconstruct L2 books from a REST/WS
snapshot plus ordered deltas. Duplicate or stale deltas (`u <= last`) are
ignored. Forward gaps (`U > last + 1`) emit a `GapEvent(expected=last+1, received=U)`;
when `U` is contiguous but `prev_update_id` (`pu`, non-zero) does not match our
last applied `u`, a `GapEvent(expected=last_u, received=pu)` is emitted with
`missing_count = abs_diff`. Any gap invalidates the book until a fresh snapshot
restores a known sequence baseline; snapshots without a sequence leave the book
unusable. `mid_price()` and `spread()` return `None` while not usable.

Both `apply_snapshot` and `apply_delta` call the event's `validate()` before
mutating book levels or advancing `last_update_id` (defense against struct
literals or direct serde decoding that bypassed `new`). Snapshots with
`is_snapshot=False` or non-positive prices are rejected. The validator targets
Binance-style `U`/`u`/`pu` chains; venue-specific sequence profiles (e.g. Binance
Spot overlap rules or Hyperliquid) are planned for the P2 gateway work.

Run real Criterion measurements with `cargo bench -p quant-orderbook` (note the
`apply_delta_4_levels` benchmark routine applies a batch of 200 pre-built deltas
per iteration after an untimed snapshot setup).
