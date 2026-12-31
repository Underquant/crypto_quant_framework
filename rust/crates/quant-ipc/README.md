# quant-ipc

P3 IPC transport layer for the Rust quant engine: wire frame codec, a single
`Transport` / `TransportPublisher` / `TransportSubscriber` contract with three
backends (`ring`, `shm`, `uds`), explicit drop/gap accounting, and `SignalGate`
for gap/connection/transport-gap signal suppression.

- Full design, wire format, semantics and limitations: `docs/p3/DESIGN.md`
- Recorded benchmarks (throughput, latency percentiles, RSS, drops):
  `docs/p3/BENCH.md`
- Benchmark CLI: `rust/apps/ipc-bench/README.md`

No `unsafe` (`#![forbid(unsafe_code)]`); local IPC only (no network sockets, no
credentials, no trading paths).

## Example: in-process ring with signal gating

```rust
use std::time::Duration;
use quant_core::{InstrumentId, MarketType, VenueId};
use quant_events::{EventEnvelope, EventTimestamps, MarketEvent, Price, Quantity, TickSide, TradeTick};
use quant_ipc::{
    ReceivedEvent, RingTransport, SignalGate, SignalGateConfig, Transport, TransportConfig,
    TransportPublisher, TransportSubscriber,
};

fn symbol() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").unwrap(),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .unwrap()
}

fn trade_envelope() -> EventEnvelope {
    let stamps = EventTimestamps::from_exchange_ms(1_700_000_000_000).unwrap();
    let event = MarketEvent::TradeTick(TradeTick {
        symbol: symbol(),
        timestamp: stamps,
        price: Price::from_str_exact("42000.50").unwrap(),
        quantity: Quantity::from_str_exact("0.0123").unwrap(),
        side: TickSide::Buy,
        trade_id: "1".to_owned(),
    });
    EventEnvelope::new(1, stamps, event).unwrap()
}

let mut transport = RingTransport::new(TransportConfig::new(64, 4096).unwrap()).unwrap();
let mut publisher = transport.publisher().unwrap();
let mut subscriber = transport.subscriber().unwrap();

let mut gate = SignalGate::with_config(SignalGateConfig::strict());
let symbol = symbol();

// Producer: queue-full is explicit, never silent.
let outcome = publisher.publish(trade_envelope()).unwrap();
assert!(outcome.is_delivered());

// Consumer: observe events through the gate before acting on signals.
if let Some(received) = subscriber.recv_timeout(Duration::from_millis(10)).unwrap() {
    let _transitions = gate.observe_received(&received);
    if gate.is_allowed(&symbol) {
        // Only signals for allowed symbols may reach strategies / OMS.
    }
}
```

For cross-process use, construct `ShmTransport::new(name, config)` (create the
subscriber before the publisher) or `UdsTransport::bind(path, config)` on the
consumer side and `UdsTransport::connect(path, config)` on the producer side,
then use the same publisher/subscriber API. The producer should call
`publisher.flush(Duration::from_secs(5))` before exiting with UDS.

## Tests and benchmarks

```bash
cargo test -p quant-ipc
cargo test -p ipc-bench --test two_process
cargo bench -p quant-ipc --bench ipc_bench
```

Integration tests: `tests/shm_transport.rs` (7), `tests/uds_transport.rs` (6),
`apps/ipc-bench/tests/two_process.rs` (5), plus 27 unit tests in `src/`.
