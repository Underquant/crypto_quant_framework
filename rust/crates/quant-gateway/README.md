# quant-gateway

Shared, venue-agnostic public market-data gateway infrastructure for the Rust
quant engine (P2). Every venue adapter (`quant-binance`, `quant-hyperliquid`)
builds on these primitives; none of them touches credentials.

## Modules

| Module | Purpose |
| --- | --- |
| `config` | `GatewayConfig` with `validate()` — no silent unsafe defaults (zero queue capacity, inverted reconnect ranges, ping interval >= stale threshold are rejected) |
| `queue` | Bounded `MarketEvent` queue (`bounded_event_queue`) with drop counters, high-water mark, non-blocking `try_publish`, and backpressured `publish().await` |
| `backoff` | Deterministic integer exponential backoff with SplitMix64 jitter (`ExponentialBackoff`) and optional max attempts |
| `rate_limit` | Integer milli-token `TokenBucket` (weights per minute), HTTP 429/418 penalty window (`Retry-After`), server `X-MBX-USED-WEIGHT-1M` reconciliation, header parsers |
| `connection` | `ConnectionMonitor` state machine: `Connected -> Degraded -> Stale` from inbound silence, ping scheduling, pong timeout, `HeartbeatTimeout` errors, `ConnectionStateEvent` builders |
| `testkit` (feature) | Loopback `MockWsServer` / `MockHttpServer` for deterministic adapter tests; no public network, no credentials |

## Design guarantees

- **Loss is visible**: dropping an event increments `QueueMetrics::dropped`; `try_publish` never blocks the socket read loop and `publish().await` applies backpressure.
- **Staleness is explicit**: a silent connection transitions through `Degraded` and `Stale` and yields `GatewayError::HeartbeatTimeout`, which adapters turn into reconnects plus `ConnectionStateEvent`.
- **Rate limits are respected before hitting the venue**: requests acquire weight from a token bucket; 429/418 responses penalise the bucket for the server-provided `Retry-After`.
- **No floating point in rate/weight accounting** (tokens are milli-units) and no floating point anywhere near prices/quantities.
- **Public-only scope**: no module reads API keys, private keys, or environment credentials; no request signing exists in this crate.

## Tests

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test  --manifest-path rust/Cargo.toml -p quant-gateway
cargo clippy --manifest-path rust/Cargo.toml -p quant-gateway --all-targets -- -D warnings
```

The timer-based tests use `tokio::time::start_paused` so refill/backoff/heartbeat
behaviour is verified deterministically without real sleeping.
