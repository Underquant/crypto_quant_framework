# ipc-bench

Benchmark CLI for the `quant-ipc` transports (`ring`, `shm`, `uds`). It measures real
transport throughput, end-to-end latency percentiles, process memory (RSS), and
drop observability (producer drops are counted and surface at the consumer as
transport sequence gaps — never silent loss).

`run`, `producer` and `consumer` each print **exactly one JSON object to stdout**;
diagnostics go to stderr only. Build with `--release` for measurements.

> The benchmark numbers quoted in `docs/p3/BENCH.md` were produced with this
> CLI; this README documents how to reproduce them.

## Usage

```sh
# In-process ring (producer main thread + consumer thread in one process)
cargo run --release -p ipc-bench -- run --transport ring \
  --events 20000 --capacity 1024 --max-frame-bytes 65536 --payload trade

# Shared memory: `run` spawns two child processes of this binary
# (auto service name `quant_ipc_bench_<pid>_<nanos>`)
cargo run --release -p ipc-bench -- run --transport shm \
  --events 20000 --capacity 1024 --max-frame-bytes 65536 --payload trade

# Unix domain socket: two child processes, socket `/tmp/qipc_b_<pid>_<nanos>.sock`
cargo run --release -p ipc-bench -- run --transport uds \
  --events 20000 --capacity 1024 --max-frame-bytes 65536 --payload trade

# Order-book snapshot payload (20 levels per side, ~1.7 KiB per frame)
cargo run --release -p ipc-bench -- run --transport shm --payload snapshot \
  --snapshot-levels 20 --events 20000 --capacity 1024 --max-frame-bytes 65536

# Optional: write the merged report to a file as well as stdout
cargo run --release -p ipc-bench -- run --transport ring --events 1000 \
  --report-file /tmp/ipc-bench-ring.json
```

### Manual two-process / single-role runs

`producer` and `consumer` are the same commands `run` spawns for `shm`/`uds`
(they are not accepted for `ring`, which is in-process only):

```sh
# 1. Consumer first: creates the subscriber (and for UDS binds the socket),
#    then writes the ready file, then receives.
ipc-bench consumer --transport uds --endpoint /tmp/qipc_demo.sock \
  --events 20000 --capacity 1024 --max-frame-bytes 65536 \
  --ready-file /tmp/qipc_ready --done-file /tmp/qipc_done \
  --report-file /tmp/qipc_consumer.json --timeout-secs 30 &

# 2. Wait for /tmp/qipc_ready, then start the producer.
ipc-bench producer --transport uds --endpoint /tmp/qipc_demo.sock \
  --events 20000 --capacity 1024 --max-frame-bytes 65536 \
  --done-file /tmp/qipc_done --report-file /tmp/qipc_producer.json
```

Backend-specific ordering requirements:

- **shm**: the subscriber must exist before the publisher publishes. Start the
  consumer, wait for `--ready-file`, then start the producer. Both sides must
  use the same endpoint (service name) and identical `--capacity` /
  `--max-frame-bytes`.
- **uds**: the consumer binds the socket path (must not already exist; the path
  must be < ~104 bytes on macOS). The producer connects with a 5 s connect
  timeout. The producer must call `flush()` before exiting (the `producer`
  role always does), which drains the writer thread and closes the socket so
  the consumer observes `IpcError::Closed`.

### Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--transport <ring\|shm\|uds>` | required | Transport backend |
| `--events <u64>` | `100000` | Number of publish attempts |
| `--capacity <usize>` | `512` | Transport queue capacity in events |
| `--max-frame-bytes <usize>` | `65536` | Max encoded payload size per frame |
| `--payload <trade\|snapshot>` | `trade` | Event payload kind |
| `--snapshot-levels <usize>` | `20` | Levels per side for `snapshot` payloads |
| `--endpoint <String>` | auto for `run`; required for producer/consumer | shm service name or UDS socket path |
| `--ready-file <Path>` | none | Consumer writes this once transport + subscriber exist |
| `--done-file <Path>` | none | Producer writes this after all publishes and `flush()` |
| `--report-file <Path>` | none | Also write this role's JSON report to a file |
| `--consumer-delay-us <u64>` | `0` | Consumer sleeps this long per received event (forces backpressure) |
| `--timeout-secs <u64>` | `30` | Hard deadline for consumer waits and orchestrator child waits |

Payloads:

- `trade`: `TradeTick` for `binance` `BTC/USDT` `LinearPerpetual` `BTCUSDT`,
  timestamp `1700000000.000 s`, price `42000.50`, quantity `0.0123`, side `Buy`,
  trade id `1234567890` (~485 B MessagePack payload, 513 B with the 28 B wire
  header).
- `snapshot`: full `OrderBookSnapshot` (`is_snapshot = true`, `sequence = Some(1)`)
  with `snapshot_levels` bids (`42000.00 - i`, quantity `1.00 + i * 0.01`) and
  asks (`42001.00 + i`, quantity `1.00 + i * 0.01`), strictly sorted best-first.

Envelope sequence stays `1` for every publish; the transport assigns its own
monotonic `transport_seq`. On a publish `Err` (including `IpcError::Closed`) the
producer counts `publish_errors`, records `first_error`, and stops publishing.

## JSON reports

### Top-level `BenchReport` (`run`)

| Field | Type | Meaning |
| --- | --- | --- |
| `transport` | string | `"ring"`, `"shm"` or `"uds"` |
| `mode` | string | `"in_process"` (ring) or `"two_process"` (shm/uds) |
| `events_requested` | u64 | Value of `--events` |
| `capacity`, `max_frame_bytes`, `snapshot_levels` | number | Echo of config |
| `payload` | string | `"trade"` or `"snapshot"` |
| `delivered` | u64 | `PublishOutcome::Delivered` count (producer) |
| `dropped` | u64 | `PublishOutcome::Dropped(QueueFull)` count (producer) |
| `publish_errors` | u64 | Publish calls returning `Err` (producer) |
| `received` | u64 | Events received and decoded by the consumer |
| `missing_events` | u64 | Sum of `ReceivedEvent::missing_before` observed |
| `transport_gaps` | u64 | Number of received events with `missing_before > 0` |
| `decode_errors` | u64 | Transport decode/validation failures (consumer metrics) |
| `transport_errors` | u64 | Consumer-side low-level transport errors |
| `bytes_published` | u64 | Encoded bytes accepted by the producer transport |
| `bytes_received` | u64 | Encoded bytes received by the consumer transport |
| `elapsed_ms` | u64 | Wall-clock duration in ms (see below; always ≥ 1) |
| `throughput_events_per_sec` | f64 | `received / (elapsed_ms / 1000.0)` (0 if elapsed is 0) |
| `latency_ns` | object | `LatencyStats` over the consumer's collected samples |
| `producer_rss_kb` | u64 | Producer process RSS after publishing (ring: process RSS after the run) |
| `consumer_rss_kb` | u64 | Consumer process RSS after receiving (ring: process RSS after the run) |
| `rss_kb_delta` | i64 | two-process: consumer RSS after − consumer RSS before; ring: process after − process before |
| `endpoint` | string | shm service name, UDS socket path, or `"ring"` |
| `producer_rss_before_kb`, `consumer_rss_before_kb` | u64 | RSS captured before transport setup (extra diagnostic fields) |

`LatencyStats`: `count`, `min_ns`, `mean_ns` (f64), `p50_ns`, `p95_ns`, `p99_ns`,
`p999_ns`, `max_ns`.

### `ProducerReport` (`producer`)

`role: "producer"`, `transport`, `events_attempted`, `delivered`, `dropped`,
`publish_errors`, `bytes_published`, `metrics` (`TransportMetrics` snapshot after
`flush()`), `elapsed_ms` (timed publish loop + `flush`), `rss_kb_before`,
`rss_kb_after`, `first_error` (`null` or first error message).

### `ConsumerReport` (`consumer`)

`role: "consumer"`, `transport`, `events_requested`, `received`,
`missing_events`, `transport_gaps`, `decode_errors`, `transport_errors`,
`bytes_received`, `metrics` (`TransportMetrics` snapshot after the receive loop),
`elapsed_ms` (active receive loop duration), `latency_ns`, `rss_kb_before`,
`rss_kb_after`, `first_error` (extra: first consumer transport error, if any).

## Measurement method

- **Latency**: for each received event, `ReceivedEvent::receive_unix_ns −
  sent_unix_ns` (producer wall clock stamped into the 28-byte wire header at
  publish time, consumer wall clock at receive/decode time). Same-host wall
  clock, nanoseconds, saturating.
- **Percentiles**: nearest-rank on the sorted samples:
  `index = ceil(p / 100 * n) - 1`, clamped to `[0, n - 1]` (`p50`, `p95`, `p99`;
  `p999` uses `999/1000`).
- **Throughput**: `received / (elapsed_ms / 1000.0)`.
  - ring (`in_process`): `elapsed_ms` is measured from just before the publish
    loop through dropping the publisher and joining the consumer thread.
  - shm/uds (`two_process`): `elapsed_ms` is measured in the orchestrator with
    `Instant::now()` from just before spawning the producer child through the
    consumer child exiting. It therefore includes producer process startup and
    the producer's 5 ms warm-up, but not the consumer child's startup (the
    orchestrator waits for `--ready-file` first). It is the wall-clock time of
    the measured two-process run, not the consumer's active loop time (which is
    reported in the consumer child's `ConsumerReport::elapsed_ms`).
  - `elapsed_ms` is clamped to at least 1 ms so throughput is always finite.
- **RSS**: `current_rss_kb()` reads the process resident set size (KiB) via the
  safe `memory-stats` crate (`physical_mem / 1024`); if the platform query is
  unavailable the value is `0`.
  `rss_kb_before` is sampled before creating the transport, `rss_kb_after`
  after publishing/receiving has finished.
- **Bytes**: `bytes_published` / `bytes_received` come from the transport
  metrics. Ring is zero-copy and always reports 0. UDS counts the full frame
  (header + payload) on the producer side and payload bytes on the consumer
  side; shm counts the full frame on both sides.
- **Warm-up**: the producer sleeps 5 ms after creating the publisher (before the
  timed publish loop) so lazily started transport threads (the UDS writer
  thread) are scheduled first. The in-process ring waits 2 ms after its consumer
  thread starts polling. Warm-up is excluded from producer/ring `elapsed_ms` but
  included in two-process orchestrator `elapsed_ms`.

## Consumer stop rules and drops

The consumer hot path drains with non-blocking `try_recv()` (yielding briefly
when empty, falling back to `recv_timeout(50ms)` after ~250 ms of idleness to
stay low-CPU). This keeps the consumer responsive enough that its own polling
granularity does not create artificial drops; `--consumer-delay-us` is the
explicit way to apply backpressure.

Stop conditions:

- `Err(IpcError::Closed)`: normal stop (UDS after the publisher flushes/drops;
  ring after the producer is dropped and the ring is drained).
- Any other `Err`: `transport_errors += 1`, record `first_error`, stop.
- Queue empty and `--done-file` exists:
  - **shm**: stop. Shared memory cannot detect peer closure, so the explicit
    done-file plus an empty queue is the stop signal; one final `try_recv()`
    catches a late frame. The producer writes the done-file only after all
    publishes (shm publishes are synchronous, so every delivered frame is
    already in the subscriber queue).
  - **uds**: keep polling for `Closed` (the reader thread must finish draining
    the socket) with a bounded 2 s grace after the done-file appears; if the
    grace expires the consumer stops normally with `transport_errors` unchanged.
  - **ring**: the done-file is ignored; `Closed` arrives when the producer is
    dropped.
- Without a done-file (or before it appears), the consumer waits; exceeding
  `--timeout-secs` is a hard error (message on stderr, non-zero exit).

Drop semantics (inherent to `quant-ipc`):

- Producer drops are counted in `dropped` and in `TransportMetrics::dropped`;
  a dropped event still consumes its transport sequence number.
- The consumer only observes a skipped sequence number when a **later** event is
  delivered (`missing_before`, `transport_gaps`, `missing_events`). Drops at the
  very tail of a stream (after the last delivered event) leave no later event to
  report them, so `missing_events <= dropped` in general.
- `received == delivered` for shm and ring: every accepted event is drained
  before the stop condition. For UDS a delivered frame is written to the socket
  by `flush()` and drained by the reader before `Closed`, so it also holds in
  normal runs.
- In `run` for `shm`/`uds` the orchestrator requires both child exit codes to be
  0 and the producer's `publish_errors == 0`; otherwise `run` exits non-zero
  with the child stderr/stdout in the error message. The orchestrator removes
  its temp directory and any auto-generated UDS socket path on exit/error.

In-process ring pacing: with `--consumer-delay-us 0`, the ring producer keeps
`published - received` (read from the shared transport metrics) below
`capacity / 2` by yielding, so OS scheduling jitter between the two threads in
one process does not create drops in a normal zero-drop run. With a non-zero
`--consumer-delay-us` the producer publishes unthrottled and overflow drops are
counted and observable as usual. (Drops for ring with delay 0 are covered by
the `quant-ipc` unit tests.)

## macOS notes

- **UDS path length**: `sun_path` is limited to roughly 104 bytes on macOS (108
  on Linux). Auto-generated endpoints are `/tmp/qipc_b_<pid>_<nanos>.sock`
  (short by construction). `UdsTransport::bind` refuses an existing path;
  dropping the bound transport unlinks it. A crashed consumer can leave a stale
  socket that must be removed manually.
- **shm memory footprint**: iceoryx2 preallocates roughly
  `(capacity + subscriber_max_borrowed_samples + 1) × (max_frame_bytes + 28)`
  bytes per publisher (plus small management segments). E.g. `--capacity 1024
  --max-frame-bytes 65536` is ~66 MiB per publisher; `--capacity 512` with the
  defaults is ~33 MiB. Reduce capacity or frame size for large sweeps. Older
  iceoryx2 segments can linger in `/tmp` / `/dev/shm` after crashes; clean them
  if service creation fails.
- **Release builds**: always use `--release` for measurements; debug builds are
  dominated by MessagePack encode/decode and validation.
- **RSS sampling**: RSS is read in-process via the safe `memory-stats` crate
  (`physical_mem / 1024`), so no external `ps` process is spawned; if the
  platform query returns `None`, RSS fields are reported as `0` (the macOS/Linux
  integration tests assert `> 0`).
- **Machine load**: shared-memory and UDS runs involve two processes plus
  background threads; run on an otherwise idle machine and repeat measurements.
