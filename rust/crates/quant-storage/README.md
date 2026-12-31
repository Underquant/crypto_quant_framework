# quant-storage

P4 data foundation for the Rust quant engine: Arrow/Parquet persistence for
`quant_events::EventEnvelope` market data with

- a **lossless raw layer** (exact `EventEnvelope` JSON per row) and a
  **standardized layer** (12 typed tables, order book levels expanded to rows),
- **hive partitioning** by `venue / market_type / symbol / date / hour` (UTC),
- deterministic **`event_id`** + persistent **dedup** (survives process restart),
- exact **`Decimal128(38, 18)`** money columns (no floats, no silent rounding),
- additive **schema evolution** (v1 → v2 example: `trades.trade_id`),
- Arrow readers with partition pruning / time filtering and a **DuckDB** query
  helper,
- a Criterion benchmark and an `ingest` CLI example.

MSRV: Rust 1.88 (required by `arrow 60`, `parquet 60`, `duckdb 1.20001.0`; the
workspace is tested with `rustc 1.101`). The crate contains no `unsafe` code
(`#![forbid(unsafe_code)]`), library code never panics, and all errors are
typed `StorageError` variants.

## Layout

```text
<root>/
├── raw/venue=<venue>/market_type=<MT>/symbol=<BASE>-<QUOTE>/date=<YYYY-MM-DD>/hour=<HH>/part-<nanos>-<counter>.parquet
└── standardized/
    ├── orderbook_snapshots/venue=.../.../part-*.parquet
    ├── orderbook_snapshot_levels/...
    ├── orderbook_deltas/...
    ├── orderbook_delta_levels/...
    ├── trades/...
    ├── funding/...
    ├── candles/...
    ├── open_interest/...
    ├── liquidations/...
    ├── instrument_metadata/...
    ├── connection_state/...
    └── gaps/...
```

- Partition columns (`venue`, `market_type`, `symbol`, `date`, `hour`) are
  **never stored as file columns**. They come from the directory names so
  DuckDB's `read_parquet(..., hive_partitioning=true)` exposes them without
  duplicate-column conflicts.
- `symbol=<BASE>-<QUOTE>`; `market_type` is `SPOT` or `LINEAR_PERPETUAL`.
- Global events (`ConnectionStateEvent { symbol: None }`) use
  `venue=_global/market_type=_none/symbol=_global` and `native_symbol = ""`.
- `date`/`hour` are UTC and derived from the **effective timestamp**:
  payload `exchange_ts_ns` → envelope `timestamps.exchange_ts_ns` →
  envelope `timestamps.receive_ts_ns`. `Candle` and `Gap` payloads carry no
  `EventTimestamps`, so they use the envelope bases.
- Partition components are validated against path metacharacters
  (`/`, `\`, `=`, control chars, `.`, `..`, empty, or unsafe venue/symbol
  strings) and rejected with `StorageError::InvalidPartitionValue`.
- Every flush writes **one Parquet file per non-empty `(table, partition)`
  group**, named `part-<unix_nanos:020>-<counter:06>.parquet`, written to a
  hidden temporary file in the destination directory and atomically renamed.
  Row order within a file is append order.

## Tables

Common columns of every standardized table that has a timestamp (all except
the two `*_levels` tables), in this order:

| column | type | notes |
| --- | --- | --- |
| `event_id` | Utf8, non-null | 32 hex chars, see below |
| `schema_version` | UInt16 | `EventEnvelope::schema_version` (event schema; the *table* schema version lives in Parquet metadata) |
| `envelope_sequence` | UInt64 | `EventEnvelope::sequence` |
| `exchange_ts_ns` | Int64, **nullable** | payload `exchange_ts_ns`, else envelope `exchange_ts_ns`, else `NULL` — the receive clock is never substituted here |
| `receive_ts_ns` | Int64 | local receive time |
| `processing_ts_ns` | Int64 | local processing time |
| `monotonic_ns` | UInt64 | process-relative clock |
| `timestamp_ms` | Int64 | effective timestamp in epoch **milliseconds** (floor, `effective_ns / 1_000_000`); may fall back to `receive_ts_ns` when no exchange timestamp exists |
| `native_symbol` | Utf8 | exchange-native symbol (`""` for global events) |

Table-specific columns:

| table | extra columns | rows per event |
| --- | --- | --- |
| `orderbook_snapshots` | `sequence` (UInt64, nullable), `is_snapshot` (Bool), `bid_level_count`, `ask_level_count` (UInt32) | 1 per snapshot |
| `orderbook_snapshot_levels` | `event_id`, `side` (`bid`/`ask`), `level_index` (UInt32), `price`, `quantity` | 1 per level (bids first, best-first index) |
| `orderbook_deltas` | `first_update_id`, `last_update_id`, `prev_update_id` (UInt64), `purge` (Bool), `bid_level_count`, `ask_level_count` (UInt32) | 1 per delta |
| `orderbook_delta_levels` | same columns as `orderbook_snapshot_levels` | 1 per level |
| `trades` | `price`, `quantity` (Decimal128(38,18)), `side` (`BUY`/`SELL`), `trade_id` (Utf8, nullable — added in v2) | 1 |
| `funding` | `funding_rate` (Decimal), `is_settled` (Bool), `next_funding_time_ns` (Int64, nullable) | 1 |
| `candles` | `interval` (Utf8), `open_time_ns`, `close_time_ns` (Int64), `open`, `high`, `low`, `close`, `volume` (Decimal), `quote_volume` (Decimal, nullable), `trade_count` (UInt64, nullable), `is_closed` (Bool) | 1 |
| `open_interest` | `open_interest` (Decimal), `open_interest_value` (Decimal, nullable) | 1 |
| `liquidations` | `side` (`BUY`/`SELL`), `price`, `quantity`, `liquidation_id` (Utf8, nullable) | 1 |
| `instrument_metadata` | `status` (Utf8), `tick_size`, `lot_size`, `contract_size` (Decimal, nullable), `max_leverage` (Decimal, nullable), `source` (Utf8) | 1 |
| `connection_state` | `scope` (`global`/`symbol`), `state` (`CONNECTED`/`DISCONNECTED`/`RECONNECTING`/`DEGRADED`/`STALE`), `reason` (Utf8, nullable) | 1 |
| `gaps` | `expected_sequence`, `received_sequence`, `missing_count` (UInt64), `detected_at_ns` (Int64), `action` (`INVALIDATE_BOOK_AND_SUSPEND_SIGNALS`) | 1 |

Raw layer table (`<root>/raw/...`):

| column | type | notes |
| --- | --- | --- |
| `event_id` | Utf8, non-null | deterministic id |
| `schema_version` | UInt16 | `EventEnvelope::schema_version` |
| `kind` | Utf8 | `ORDER_BOOK_SNAPSHOT`, `ORDER_BOOK_DELTA`, `TRADE_TICK`, `FUNDING_EVENT`, `CANDLE`, `CONNECTION_STATE`, `GAP`, `OPEN_INTEREST`, `LIQUIDATION`, `INSTRUMENT_METADATA` |
| `envelope_json` | Utf8 | exact `serde_json::to_string(&EventEnvelope)` produced before standardization; decodes back to an equal, validating `EventEnvelope` |

`TableKind` enumerates all 13 tables (`TableKind::ALL`): the 12 standardized
tables above plus `TableKind::Raw`. `TableKind::as_str()` / `Display` return
the snake_case table name (`trades`, `orderbook_snapshots`, ..., `raw`);
`FromStr` also accepts the SCREAMING_SNAKE_CASE event-kind names as aliases
(`TRADE_TICK` → `Trades`, `ORDER_BOOK_SNAPSHOT` → `OrderBookSnapshots`, ...).
`TableKind::is_raw()`, `layer_dir()` (`raw` / `standardized`),
`has_timestamp_column()` (false for the two level tables) and
`source_event_kind()` are available for tooling.

### Raw vs standardized

- **Raw** is the audit/replay log: one row per ingested event, lossless. When
  `raw_enabled = false` the raw layer is not written at all (dedup restore then
  scans the standardized tables instead).
- **Standardized** tables are typed projections for analytics. Order book
  snapshots and deltas are split into a header row (one per event) and level
  rows (one per price level) that join on `event_id`.
- The raw layer stores the parsed `EventEnvelope` JSON, not exchange wire
  frames; the venue adapters drop the original frame after parsing.

## `event_id` and dedup

`event_id(envelope) -> String` is the 32-character lower-case hex encoding of
a **128-bit FNV-1a** hash (implemented in-crate, no extra dependency; not a
cryptographic hash) over unambiguous, length/tag-prefixed fields:

1. event kind tag (`ORDER_BOOK_SNAPSHOT`, `TRADE_TICK`, ...),
2. instrument canonical id (`binance:BTC/USDT:LINEAR_PERPETUAL`) or `_global`,
3. resolved exchange timestamp in nanoseconds (`none` when absent),
4. every payload field: order book levels (price/quantity as **normalized**
   decimal strings, so `42000.50` == `42000.5`), update ids, sequence,
   `purge`, `trade_id`, `side`, funding rate/settled/next time, all candle
   fields, connection `state`/`reason`, gap fields, open interest, liquidation
   fields, metadata fields.

Deliberately **excluded**: `receive_ts_ns`, `processing_ts_ns`,
`monotonic_ns`, and `envelope.sequence`. Receiving or replaying the same venue
event at different wall-clock times therefore yields the same `event_id`.

With `StorageConfig.dedup = true` (default):

- `append_envelope` first computes the deterministic `event_id` and, with dedup
  enabled, returns `Ok(AppendOutcome::Duplicate { event_id })` when the id was
  already stored or buffered. For a new id, validation and conversion run
  **before** any buffer or seen-set is touched: a rejected event leaves no
  buffered rows, never enters the seen set and is reported as `Err`. Only a
  fully converted event is buffered and marked seen, returning
  `Ok(AppendOutcome::Stored { event_id, rows_buffered })`. (Because dedup keys
  on business content, replaying an envelope whose business fields match a
  stored event is reported as `Duplicate` even if its envelope-level fields
  such as `sequence` are malformed.)
- `ParquetStore::open` restores the seen set by reading the `event_id` column
  of existing Parquet files: the `raw` table when `raw_enabled = true` and it
  has files; otherwise (raw disabled, or a root first written with
  `raw_enabled = false`) the ten standardized primary tables (the two level
  tables share their parent's ids). Dedup therefore survives process restarts.
- `dedup = false` disables duplicate skipping entirely (duplicates are stored
  again).

## Decimal precision / scale

All price/quantity/rate columns are Arrow `Decimal128(38, 18)`. A
`rust_decimal::Decimal` is normalized and then scaled by `10^18`:

- normalized fractional digits `> 18` → `StorageError::UnsupportedDecimalPrecision`
  (never rounded; e.g. `1e-19` is rejected),
- scaled magnitude `>= 10^38` or `i128` overflow → `StorageError::DecimalOverflow`,
- trailing zeros do not consume precision (`42000.5000` → `42000.5`),
  values `42000.5`, `0.0123`, funding `0.0001` / `-0.0003`, `12345.678`, ... are
  stored and read back exactly,
- `decimal_to_storage(Decimal) -> Result<i128>` and
  `decimal_from_storage(i128) -> Result<Decimal>` are public helpers; the
  reverse conversion fails with `DecimalOverflow` for values outside
  `rust_decimal`'s 96-bit mantissa.

Decimal storability is validated during conversion (`convert_envelope`) before
anything is buffered, so an unstorable decimal fails the whole event
explicitly.

## Schema evolution

Every Parquet file carries two custom metadata entries:
`quant.table = <table name>` and `quant.schema_version = <u16>`.
`CURRENT_SCHEMA_VERSION = 2`.

| file version | behavior |
| --- | --- |
| missing `quant.schema_version` | treated as `LEGACY_SCHEMA_VERSION = 1` |
| `1 <= version <= CURRENT` | projected onto the current table schema: existing columns are kept (type-checked), columns added since the file was written are filled with typed **nulls**, unknown extra file columns are dropped, row order is preserved |
| `version > CURRENT` | `StorageError::UnsupportedSchemaVersion { table, found, supported }` |

- A mismatching declared table name (`quant.table` != directory table) fails
  with `StorageError::CorruptData`; a present column with the wrong Arrow type
  fails with `StorageError::IncompatibleSchema`; a missing non-nullable column
  fails with `StorageError::MissingColumn`.
- Version 1 → 2 demo: `trades` v1 = common columns + `price`, `quantity`,
  `side`; v2 adds the nullable `trade_id` (Utf8). Reading a hand-written v1
  file returns the current schema with `trade_id = NULL`.
- Writers always write `CURRENT_SCHEMA_VERSION`.
- Not supported (additive nullable columns only): renames, type widening,
  column removal, automatic rewrite/migration of old files.

## Reading

`ParquetStore::read_table(table, &QueryFilter) -> Result<StoredTable>`:

- `QueryFilter { venue, market_type, symbol, start_ns, end_ns }` with builder
  methods `with_venue/with_market_type/with_symbol/with_start_ns/with_end_ns/
  with_time_range_ns`. `symbol` matches the `<BASE>-<QUOTE>` partition (or
  `_global`).
- Files are enumerated under the table directory (raw: `<root>/raw`,
  standardized: `<root>/standardized/<table>`), pruned by venue / market type /
  symbol and by UTC `date`/`hour` partition versus `[start_ns, end_ns)`.
  A missing table directory yields an empty `StoredTable` with the current
  schema.
- Row-level time filtering uses the `timestamp_ms` column at **millisecond
  granularity**: `timestamp_ms >= floor(start_ns / 1e6)` and
  `timestamp_ms < floor(end_ns / 1e6)` (inclusive start, exclusive end).
- The two level tables have no timestamp column and are filtered by partition
  only. Raw rows are filtered by decoding each envelope and comparing its
  effective timestamp with the same ms rule.
- `StoredTable { table, schema, batches, files, rows }`: `schema` is the
  current table schema, all `batches` share it, `files` lists the pruned files
  that were read, `rows` is the filtered row count.
- `read_raw_envelopes(&QueryFilter) -> Result<Vec<EventEnvelope>>` decodes and
  validates raw rows (equal to the ingested envelopes) in file order: files
  sorted by path, row order (= append order) preserved within each file.
- `list_files(table) -> Result<Vec<PathBuf>>` and
  `table_row_counts(&QueryFilter) -> Result<BTreeMap<String, usize>>` (keys are
  table names) support integrity checks.

## DuckDB queries

`DuckDbEngine` wraps `duckdb::Connection` (duckdb 1.20001.0, MIT; the default
`libduckdb-sys/download-lib` feature downloads a prebuilt DuckDB library on
first build, so the first build needs network access).

```rust
use quant_storage::{DuckDbEngine, StorageLayer, TableKind};

let engine = DuckDbEngine::in_memory()?;
let glob = DuckDbEngine::glob(root, StorageLayer::Standardized, TableKind::Trades)?;
// glob = "<abs root>/standardized/trades/venue=*/market_type=*/symbol=*/date=*/hour=*/*.parquet"
engine.execute(&format!(
    "CREATE VIEW trades AS SELECT * FROM read_parquet('{glob}', hive_partitioning=true)"
))?;

// Hive partition columns + exact decimals + time window with typed params.
let rows = engine.query_rows(
    "SELECT venue, market_type, symbol, date, hour, CAST(price AS VARCHAR), trade_id \
     FROM read_parquet(?, hive_partitioning=true) \
     WHERE timestamp_ms >= ? AND timestamp_ms < ? \
     ORDER BY timestamp_ms, trade_id",
    duckdb::params![glob.clone(), 1_700_000_000_000_i64, 1_700_000_000_001_i64],
    |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    },
)?;

// Join header and level rows; count distinct events; raw kind histogram.
let levels_glob = DuckDbEngine::glob(root, StorageLayer::Standardized, TableKind::OrderBookSnapshotLevels)?;
let joined = engine.scalar_i64(
    "SELECT COUNT(*) FROM read_parquet(?, hive_partitioning=true) s \
     JOIN read_parquet(?, hive_partitioning=true) l USING (event_id)",
)?;
```

Helpers on `DuckDbEngine`:

| method | purpose |
| --- | --- |
| `in_memory()`, `open(path)` | create a connection |
| `glob(root, StorageLayer, TableKind)` (also free fn `glob`) | wildcard pattern selecting the layer/table files, absolute path |
| `query_rows(sql, params, map)` | generic parameterized query with a `duckdb::Row` mapper (`params![]` / `[]` / `duckdb::params_from_iter`) |
| `query_strings(sql)`, `query_strings_with_params(sql, &[&str])` | first column as `String` (use `CAST(... AS VARCHAR)` for non-text values) |
| `query_i64(sql)`, `query_i64_with_params(sql, &[i64])` | first column as `i64` |
| `scalar_i64(sql)`, `scalar_i64_with_params(sql, &[i64])`, `scalar_string(sql)` | single value (missing row → `InvalidQuery`) |
| `execute(sql)` | statements without results (`CREATE VIEW`, ...) |

Notes:

- Only the hive-partitioned layout under `<root>/standardized/<table>/` and
  `<root>/raw/` is supported by `glob`; `StorageLayer::Raw` only accepts
  `TableKind::Raw`.
- `read_parquet` fails when the glob matches no file (e.g. a table that was
  never written), so guard queries by checking `list_files(table)` first.
- Files with different column sets (v1 vs v2 `trades`) can be read together
  with `read_parquet(..., union_by_name=true)`; the Rust reader already
  projects both to the current schema.
- `CAST(decimal_col AS VARCHAR)` prints `Decimal128(38,18)` values with 18
  fractional digits (e.g. `42000.500000000000000000`); numeric comparisons and
  arithmetic are exact.

## API usage

```rust
use quant_events::EventEnvelope;
use quant_storage::{AppendOutcome, ParquetStore, QueryFilter, StorageConfig, TableKind};

fn demo(envelopes: &[EventEnvelope], root: &std::path::Path) -> quant_storage::Result<()> {
    let mut store = ParquetStore::open(
        StorageConfig::new(root)                                  // root; Snappy, dedup, raw, buffer 1024
            .with_compression(quant_storage::Compression::Zstd)  // Snappy (default) | Zstd | Uncompressed
            .with_dedup(true)
            .with_raw_enabled(true)
            .with_max_buffered_events(1024),
    )?;

    // One event at a time (auto-flushes when max_buffered_events is reached).
    match store.append_envelope(&envelopes[0])? {
        AppendOutcome::Stored { event_id, rows_buffered } => { /* raw row + standardized rows buffered */ }
        AppendOutcome::Duplicate { event_id } => { /* skipped */ }
    }

    // Batch API: append all, flush, receive accumulated statistics.
    let report = store.append_envelopes(envelopes)?;
    println!(
        "stored={} duplicates={} files={} rows={}",
        report.events_stored,
        report.duplicates_skipped,
        report.files_written,
        report.total_rows_written()
    );

    // Explicit flush returns the accumulated report since the previous flush
    // (including statistics of automatic flushes).
    let report = store.flush()?;

    // Read one table, filtered by partition and a half-open time window.
    let filter = QueryFilter::new()
        .with_venue("binance")
        .with_market_type("LINEAR_PERPETUAL")
        .with_symbol("BTC-USDT")
        .with_time_range_ns(1_700_000_000_000_000_000, 1_700_000_030_000_000_000);
    let trades = store.read_table(TableKind::Trades, &filter)?;
    assert!(trades.schema.field_with_name("trade_id").is_ok());

    // Replay: raw envelopes equal the ingested values (in file order).
    let raw = store.read_raw_envelopes(&QueryFilter::new())?;
    println!("raw envelopes: {}", raw.len());
    Ok(())
}
```

`WriteReport` fields: `events_stored`, `duplicates_skipped`, `raw_rows_written`,
`rows_written` (standardized), `files_written`, `tables: BTreeMap<String, u64>`
(rows per table name, includes `raw` and the level tables). Helpers:
`rows_for(TableKind)`, `total_rows_written()`, `merge()`, `is_empty()`.
`ParquetStore` accessors: `config()`, `root()`, `buffered_events()`,
`seen_event_count()`, `is_seen(id)`.

Conversion building blocks (public for tests/benches): `convert_envelope(&envelope, event_id, include_raw) -> Result<Vec<TableRecord>>`,
`build_batch(TableKind, &[Row]) -> Result<RecordBatch>`, `event_id(&envelope) -> String`,
`event_kind_name(&MarketEvent) -> &'static str`, `resolve_exchange_ts_ns`,
`resolve_effective_ts_ns`, `envelope_timestamp_ms`, the typed row structs
(`CommonRow`, `RawRow`, `TradeRow`, ...) and `Row` / `TableRecord`.

## Ingest example (CLI)

Reads a JSONL file of `EventEnvelope` records (one per line), validates each
line and writes them into `--root`, then prints one JSON line:

```text
cargo run -p quant-storage --example ingest -- --input fixtures/p4/sample_events.jsonl --root fixtures/p4/parquet_sample
{"duplicates":0,"events":13,"files":19,"rows":32,"stored":13}
```

Fields: `events` (input lines), `stored` (accepted events), `duplicates`
(skipped by dedup), `files` (Parquet files written), `rows` (rows written =
raw + standardized, level rows counted individually). Optional flags:
`--compression snappy|zstd|uncompressed`, `--no-dedup`, `--no-raw`, `--help`.
Re-running against the same root prints `{"duplicates":13,...,"stored":0}`.
The committed `fixtures/p4/parquet_sample/` is generated with the command
above (see `fixtures/p4/README.md`).

## Tests

```text
cargo test -p quant-storage
cargo fmt --manifest-path rust/Cargo.toml -p quant-storage -- --check
cargo clippy --manifest-path rust/Cargo.toml -p quant-storage --all-targets -- -D warnings
```

- Unit tests (`src/*.rs`): `event_id` determinism/exclusions, decimal
  conversion/precision limits, partition date/hour (`1_700_000_000_000 ms` =
  `2023-11-14 22:13:20 UTC` → `date=2023-11-14`, `hour=22`), filter matching
  and partition pruning, schema shapes/column counts, conversion of every
  event kind.
- Integration tests (`tests/`): `roundtrip` (all event kinds, raw ↔ standardized,
  exact decimals, partition paths, auto-flush), `dedup` (in-process, batch,
  across reopen with and without raw), `replay` (two independent roots,
  reordered replay, clock skew), `evolution` (v1 `trades` fills `trade_id =
  NULL`, v99 rejected, current files carry version 2), `duckdb` (hive columns,
  time windows, joins, distinct counts, raw kind counts), `api_surface`
  (config validation, `TableKind` names/aliases, nullable columns, empty order
  books, raw-disabled mode, nested roots).
- DuckDB note: `hive_partitioning=true` auto-detects the `date=` component as
  `DATE` (and leaves `hour=` as `VARCHAR`); `CAST(date AS VARCHAR)` when a
  string is required. The Rust `query_strings`/`scalar_string` helpers check
  the column type, so cast non-text columns in SQL.

## Benchmarks

```text
cargo bench -p quant-storage --bench storage_bench -- --warm-up-time 1 --measurement-time 2
```

Criterion groups (sample size 20): `event_id::trade_tick`,
`standardize_trade::{convert_envelope_and_build_batch, convert_envelope_only,
build_batch_from_rows}`, `write_read_1000_trades::append_flush_read_trades`
(1000 trade envelopes: open + append/flush raw & standardized + read back
trades and raw; throughput reported in elements/s). Results are recorded in
`docs/p4/BENCH.md`.

Last local run (macOS ARM64, `--warm-up-time 1 --measurement-time 2`):

| benchmark | time (median) | throughput |
| --- | --- | --- |
| `event_id/trade_tick` | 516.83 ns | — |
| `standardize_trade/convert_envelope_only` | 1.629 µs | — |
| `standardize_trade/build_batch_from_rows` | 2.942 µs | — |
| `standardize_trade/convert_envelope_and_build_batch` | 6.063 µs | — |
| `write_read_1000_trades/append_flush_read_trades` | 5.930 ms | 168.65 Kelem/s |

These are single-machine sample numbers, not a capacity guarantee.

## Limits and design notes

- **Single writer**: one `ParquetStore` instance owns one root; there is no
  file lock. Multi-process concurrent writes to the same root are not
  supported (file names are timestamp+counter based).
- **Small files**: every flush writes new part files; there is no compaction
  or retention job yet.
- **Dedup index cost**: `open()` scans existing `event_id` columns; fine for
  research-scale data, not an incremental index/manifest.
- **Ordering**: rows are written in append order per partition; reads return
  files sorted by path, rows in file order. Raw envelopes are therefore
  returned in partition/file order, not global ingest order. File bytes are
  not reproducible across runs (names contain wall-clock nanoseconds); logical
  content is.
- **Time filter granularity** is milliseconds (`timestamp_ms`); sub-millisecond
  boundaries are floored. Events are stored as-is: out-of-order/late events are
  accepted and partitioned by their own effective timestamp, there is no
  watermark or lateness rejection.
- **Level tables** carry no timestamp; they can only be filtered by partition.
- **Schema evolution** is additive-nullable only.
- **Raw layer** stores `EventEnvelope` JSON, not exchange wire frames.
- **DuckDB** needs the prebuilt library download on first build (network);
  `read_parquet` errors on an empty glob.
- `TableKind::as_str()` returns snake_case table names; the SCREAMING_SNAKE_CASE
  names are the raw-layer `kind` values (`event_kind_name`) and are accepted as
  `FromStr` aliases.
- `TableKind::schema()` / `fields()` return the schema at
  `CURRENT_SCHEMA_VERSION`; `decimal_data_type()` returns `Decimal128(38,18)`.
- `AppendOutcome` is `Stored { event_id, rows_buffered }` or
  `Duplicate { event_id }` (helper methods `event_id()`, `is_stored()`,
  `is_duplicate()`).
