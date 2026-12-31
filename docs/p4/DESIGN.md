# P4 数据底座设计说明

> 范围：P4「数据底座」交付——`market-gateway` 接入 `quant-ipc` 输出、`quant-storage` 的 Arrow/Parquet 标准化落盘与 schema evolution、原始/标准化分离、去重与回放一致性、venue/market_type/symbol/date/hour 分区、DuckDB 查询、IPC→Parquet sink 与端到端链路。
> 本轮不接真实交易、不写入任何凭证；`market-gateway` 仍只处理公开行情。
> 实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.4 与 `docs/p4/BENCH.md`，待确认事项见 `docs/p4/TODO.md`。

## 1. 交付物

| 路径 | 说明 |
| --- | --- |
| `rust/crates/quant-events` | 新增 `OpenInterestEvent`、`LiquidationEvent`、`InstrumentMetadataEvent` 及其校验、单测；`MarketEvent` 现覆盖 snapshot/delta/trade/funding/candle/connection_state/gap/OI/liq/metadata |
| `rust/apps/market-gateway` | 新增 `--ipc-transport ring|shm|uds` 输出（`src/ipc.rs`）、`--ipc-endpoint/capacity/max-frame-bytes/ready-file/ready-timeout-secs/flush-timeout-secs`、`IpcSummary` JSON 字段、ring 内置 drainer、双进程 IPC 集成测试 |
| `rust/crates/quant-storage` | 新增 crate：13 种表（raw + 10 类事件表 + 2 张 levels 表）、分区、原始/标准化双写、确定性 event_id 去重、schema evolution、Arrow reader、DuckDB 查询引擎、Criterion bench、示例 `examples/ingest.rs` |
| `rust/apps/storage-sink` | 新增 CLI：消费 `shm/uds` IPC 事件写入 `quant-storage`，输出单行 JSON 汇总，支持 ready-file/events/done-file 停止条件 |
| `fixtures/p4/sample_events.jsonl` + `parquet_sample/` | 13 条覆盖全部事件类型的 JSONL 与 Rust 生成的 Parquet 样例（Python DuckDB 互操作测试使用） |
| `tests/test_rust_parquet_interop.py` | Python 侧互操作测试：DuckDB 读取 Rust 写出的 Parquet（hive 分区、Decimal128、raw JSON、时间窗口、join、去重计数） |

## 2. `market-gateway` 接入 IPC

### 2.1 数据流

```
Binance/Hyperliquid 适配器 ──▶ 本地有界队列(quant-gateway) ──▶ consumer task
                                                               ├─ EventSummary 计数
                                                               └─ IpcOutput: envelope_from_event(seq, event) → TransportPublisher.publish
                                                                       ├─ ring: 进程内 RingTransport + 内置 drainer 线程
                                                                       ├─ shm : ShmTransport::new(endpoint).publisher()
                                                                       └─ uds : UdsTransport::connect(endpoint).publisher()
```

- 只在本地队列的消费端做 IPC 发布，适配器/本地队列语义不变；无 IPC 参数时 stdout JSON 与 P3 前完全一致（`ipc` 字段 `skip_serializing_if` 省略）。
- 每个事件分配 `IpcOutput.next_sequence`（从 1 递增），调用 `quant_ipc::envelope_from_event` 生成并校验 `EventEnvelope`，再 `publish`。
- 丢事件绝不静默：`Delivered` → `published += 1`；`Dropped(QueueFull)` → `dropped += 1` 且 `tracing::warn!`（序列号照常消耗，下游可观测 `missing_before`）；`Err` → `publish_errors += 1` 且 warn，`IpcError::Closed` 置 `closed=true`，本地队列继续排空，不中断 replay。

### 2.2 CLI 参数

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--ipc-transport <ring\|shm\|uds>` | 无 | 不指定则不启用 IPC；`ring` 为进程内自包含（内置 drainer 线程） |
| `--ipc-endpoint <String>` | 无 | `shm` 服务名或 `uds` socket 路径；`shm`/`uds` 必填且非空，`ring` 忽略 |
| `--ipc-capacity <usize>` | 1024 | IPC 队列容量（>0，经 `TransportConfig::new` 校验） |
| `--ipc-max-frame-bytes <usize>` | 131072 | 单帧最大 payload（默认 `DEFAULT_MAX_FRAME_BYTES`，允许 [64, 16 MiB]） |
| `--ipc-ready-file <Path>` | 无 | 启动 transport 前等待该文件出现（消费者先建 SHM subscriber / UDS bind 的握手） |
| `--ipc-ready-timeout-secs <u64>` | 10 | 等待 ready-file 的超时 |
| `--ipc-flush-timeout-secs <u64>` | 5 | 结束时 `TransportPublisher::flush` 超时（UDS 排空 writer 并关闭 socket） |

错误处理：`shm/uds` 缺 endpoint、容量/帧大小非法、`shm` 配置指纹不匹配、UDS connect 超时、ready-file 超时都会在 adapter/replay 启动前返回错误（非零退出码，stderr 说明）。

### 2.3 `IpcSummary`（stdout JSON 的可选 `ipc` 字段）

```json
{
  "transport": "uds",
  "endpoint": "/tmp/qipc_gw_123.sock",
  "published": 330,
  "dropped": 0,
  "publish_errors": 0,
  "conversion_errors": 0,
  "bytes_published": 173000,
  "transport_errors": 0,
  "closed": false,
  "received": 330,          // 仅 ring（内置 drainer）
  "missing_events": 0,      // 仅 ring
  "transport_gaps": 0,      // 仅 ring
  "decode_errors": 0        // 仅 ring
}
```

`finished` 时调用 `flush` 并取 transport metrics 快照：`bytes_published`、`transport_errors`、`closed` 来自最终 metrics；`flush_error` 仅在出错时出现。

### 2.4 双进程握手

- **UDS**：消费者先 `UdsTransport::bind(path)` + `subscriber()`（必要时写 ready-file），生产者 `connect` 自带 `connect_timeout` 重试；生产者 `flush` 后消费者读到 `Closed`。
- **SHM**：消费者必须先创建 subscriber（否则 iceoryx2 不投递）；推荐消费者写 `--ipc-ready-file`，生产者启动时等待该文件；SHM 无对端关闭检测，消费者以 `--events N` 或 `--done-file` + 空队列结束。
- **ring**：CLI 内置 drainer 消费并统计 `received/missing_events/transport_gaps/decode_errors`，drop 后通过 `Closed` 退出。

## 3. `quant-storage` 存储模型

### 3.1 目录分区（hive 风格）

```
<root>/
├── raw/
│   └── venue=<venue>/market_type=<SPOT|LINEAR_PERPETUAL>/symbol=<BASE>-<QUOTE>/date=<YYYY-MM-DD>/hour=<HH>/part-*.parquet
└── standardized/
    ├── orderbook_snapshots/venue=.../market_type=.../symbol=.../date=.../hour=.../part-*.parquet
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

- 分区列 `venue/market_type/symbol/date/hour` **不写入 Parquet 文件列**，而由目录路径提供：DuckDB `read_parquet(..., hive_partitioning=true)` 自动暴露这些列，避免与文件内同名列冲突；现有 Python `storage/duckdb_query.py` 与 `storage/parquet_store.py` 的查询习惯保持一致（另有 `timestamp_ms` 列，见 3.3）。
- `symbol=<BASE>-<QUOTE>`（与 Python `_symbol_partition` 的 base-quote-market_type 思路一致，market_type 拆成独立分区层）；`native_symbol` 保留为文件列。
- 全局事件（`ConnectionStateEvent { symbol: None }`）分区为 `venue=_global/market_type=_none/symbol=_global`，`native_symbol=""`，同时在 `connection_state.scope` 标 `"global"`。
- `date/hour` 使用 UTC，由 effective timestamp 决定：payload 的 `exchange_ts_ns` > envelope `exchange_ts_ns` > `receive_ts_ns`；`Candle`/`Gap` 没有 payload `EventTimestamps`，使用 envelope 时基（P1 约定）。

### 3.2 原始/标准化双写

- **raw 层**（`<root>/raw/...`）：每条 `EventEnvelope` 一行，列为 `event_id`、`schema_version`、`kind`、`envelope_json`。`envelope_json` 是标准化前 `EventEnvelope` 的精确 JSON（`serde_json::to_string`），保留完整四时基与事件字段，可解码回 `EventEnvelope` 并 `validate()`，用于重放、审计与重新标准化。
- **standardized 层**：把事件拆成强类型列，便于 DuckDB/Arrow 分析；L2 盘口快照/增量拆为「头表 + levels 表」（每档一行），避免嵌套 list 列。
- 说明（限制）：当前 raw 层保存的是“解析后的 `EventEnvelope` JSON”，不是交易所原始 wire 字节/JSON 帧；保留交易所原始帧需要在适配器层增加 raw-frame 旁路（见 `docs/p4/TODO.md`）。

### 3.3 表与列

公共列（所有事件表）：
`event_id` Utf8（非空）、`schema_version` UInt16（`EventEnvelope.schema_version`）、`envelope_sequence` UInt64、`exchange_ts_ns` Int64（可空）、`receive_ts_ns` Int64、`processing_ts_ns` Int64、`monotonic_ns` UInt64、`timestamp_ms` Int64（effective ts / 1e6，供现有查询层默认时间列使用）、`native_symbol` Utf8。

| 表 | 额外列 | 说明 |
| --- | --- | --- |
| `orderbook_snapshots` | `sequence`(U64 nullable), `is_snapshot`(Bool), `bid_level_count`/`ask_level_count`(U32) | 每快照一行 |
| `orderbook_snapshot_levels` | `event_id`, `side`("bid"/"ask"), `level_index`(U32), `price`/`quantity`(Decimal128(38,18)) | 每档一行，与头表 `event_id` join |
| `orderbook_deltas` | `first_update_id`/`last_update_id`/`prev_update_id`(U64), `purge`(Bool), `bid_level_count`/`ask_level_count`(U32) | 每 delta 一行 |
| `orderbook_delta_levels` | 同 snapshot levels | 每档一行 |
| `trades` | `price`, `quantity`（Decimal128(38,18)）, `side`("BUY"/"SELL"), `trade_id`(Utf8) | |
| `funding` | `funding_rate`(Decimal), `is_settled`(Bool), `next_funding_time_ns`(Int64 nullable) | |
| `candles` | `interval`(Utf8), `open_time_ns`/`close_time_ns`(Int64), `open`/`high`/`low`/`close`/`volume`(Decimal), `quote_volume`(Decimal nullable), `trade_count`(U64 nullable), `is_closed`(Bool) | |
| `open_interest` | `open_interest`(Decimal), `open_interest_value`(Decimal nullable) | |
| `liquidations` | `side`("BUY"/"SELL"), `price`, `quantity`, `liquidation_id`(Utf8 nullable) | |
| `instrument_metadata` | `status`(Utf8), `tick_size`/`lot_size`/`contract_size`(Decimal nullable), `max_leverage`(Decimal nullable), `source`(Utf8) | |
| `connection_state` | `scope`("global"/"symbol"), `state`(SCREAMING_SNAKE_CASE), `reason`(Utf8 nullable) | |
| `gaps` | `expected_sequence`/`received_sequence`/`missing_count`(U64), `detected_at_ns`(Int64), `action`(Utf8) | |
| `raw`（raw 层） | `event_id`, `schema_version`, `kind`, `envelope_json` | 路径在 `<root>/raw/...` |

### 3.4 金额精度

- `Price`/`Quantity`/`Decimal` 映射为 `Decimal128(38, 18)`：以 `rust_decimal::Decimal` 为依据，规范化后若小数位 > 18 则返回错误（不静默四舍五入）；缩放后检查绝对值 < 10^38 且不溢出 i128。交易所常规价格/数量（≤ 8 位小数）与资金费率（常见 4–6 位）可精确表示。
- 不使用 `f64` 存储价格/数量。
- 读回时 `Decimal128(38,18)` → `rust_decimal::Decimal`（scale 18），数值精确相等（尾随零不影响比较）。

### 3.5 确定性 `event_id` 与去重

- `event_id` = 128-bit FNV-1a 的 32 位十六进制字符串（实现于 crate 内，无额外依赖；用于去重/关联，不是密码学哈希）。
- 哈希材料只包含**确定性业务字段**：事件类型、instrument canonical、exchange timestamp（或 `none`）以及该变体的业务字段（档位、update id、价格/数量字符串、trade_id、reason/state、status/source 等）；**明确排除** `receive_ts_ns`、`processing_ts_ns`、`monotonic_ns`。因此同一 fixture 重放两次（本地接收/处理时钟不同）会得到相同 `event_id`。
- `StorageConfig.dedup`（默认开启）：`append_envelope` 先查内存已见集合（`open()` 时扫描已有 Parquet 的 `event_id` 恢复，跨重启持久），命中则返回 `Ok(AppendOutcome::Duplicate)` 并计入 `duplicates_skipped`，不写 raw/standardized；批内重复同样去重。
- 校验/转换失败发生在写入缓冲与标记已见之前：返回 `Err`，不留下半写状态。
- 回放一致性：同一组事件按相同顺序写入两个独立 root，查询结果（按 `(exchange_ts_ns, envelope_sequence, event_id)` 排序）逐行一致；raw 解码出的 `EventEnvelope` 与输入一致。文件级字节不承诺完全相同（文件名含时间戳），逻辑内容一致。

### 3.6 Schema evolution

- 每个 Parquet 文件带自定义元数据 `quant.table`（表名）与 `quant.schema_version`（u16，当前 `CURRENT_SCHEMA_VERSION = 2`）。
- 演进规则（向后兼容的列新增）：reader 读取文件元数据：
  - `version <= CURRENT`：按当前 schema 投影，文件缺失的当前可空列填 `NULL`；
  - `version > CURRENT`：返回 `StorageError::UnsupportedSchemaVersion { table, found, supported }`；
  - 缺少元数据的旧文件（legacy）按 `version = 1` 处理。
- 当前演示：`trades` v1 = 公共列 + `price/quantity/side`，v2 新增可空 `trade_id`；测试手工写 v1 文件验证 null 填充，v99 文件验证拒绝。
- 未实现（登记 TODO）：列重命名/类型拓宽/删除列、自动重写迁移旧文件、跨版本 schema registry 服务。

### 3.7 写入、批次与原子性

- `ParquetStore::append_envelope` 在内存按 `(TableKind, 分区目录)` 缓冲行；`flush()` 将每个分组写成 `part-<unix_nanos>-<counter>.parquet`（同目录临时文件写完 `rename` 原子替换，避免半文件），使用配置的压缩（Snappy 默认 / Zstd / Uncompressed）。
- `max_buffered_events`（默认 1024）达到阈值时在 `append_envelope` 内自动 flush；`append_envelopes(&[..])` 批量追加 + flush 返回 `WriteReport`。
- 目录创建、空 flush（0 行）返回零报告；单个事件会在 raw 写 1 行、标准化写 1 行（或 1 头 + N 档位行）。
- 写入/读取使用 `tracing::debug!` 输出文件数/行数/耗时；错误信息包含路径与表名。

### 3.8 读取与查询

- `ParquetStore::read_table(table, &QueryFilter)`：按 `venue/market_type/symbol` 过滤分区路径（前缀剪枝），按 `start_ns/end_ns`（换算到 `timestamp_ms`）过滤行，执行 schema evolution 投影，返回 `StoredTable { table, schema, batches, files, rows }`；缺失表返回空结果。
- `read_raw_envelopes(&QueryFilter)`：读 raw 层 `envelope_json` 并解码+校验，用于回放对比/重新标准化。
- `list_files(table)`、`table_row_counts(&filter)` 辅助完整性检查。
- **DuckDB**：`DuckDbEngine` 封装 `duckdb`（1.20001.0，MIT；通过 `libduckdb-sys` 的 `download-lib` 获取预编译库，首次构建需要网络），提供 `in_memory()/open()`、`glob(root, layer, table)`、`query_strings(sql)`、`scalar_i64(sql)`。测试直接执行真实 DuckDB SQL：
  - `read_parquet(glob, hive_partitioning=true)` 验证分区列（venue/market_type/symbol/date/hour）；
  - `WHERE timestamp_ms >= ? AND timestamp_ms < ?` 时间窗口（与 `storage/duckdb_query.py` 默认列一致）；
  - `orderbook_snapshots JOIN orderbook_snapshot_levels USING(event_id)`、`COUNT(DISTINCT event_id)` 去重检查、raw 层 `kind` 计数；
  - Python 侧 `tests/test_rust_parquet_interop.py` 用现有 `DuckDBQueryEngine` 读 `fixtures/p4/parquet_sample/`，验证 Rust↔Python 跨语言互操作。

## 4. `storage-sink` 与端到端链路

```
market-gateway (fixture replay / live) ──IPC(shm|uds)──▶ storage-sink ──▶ ParquetStore
   --ipc-transport --ipc-endpoint                          --transport --endpoint --root
```

`storage-sink` 参数：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--transport <shm\|uds>` | 必填 | 跨进程 transport；ring 仅进程内，不适用于独立 sink 进程 |
| `--endpoint <String>` | 必填 | SHM 服务名 / UDS socket 路径（需与 gateway 一致） |
| `--root <Path>` | 必填 | Parquet root（raw/ 与 standardized/ 生成在其下） |
| `--capacity <usize>` | 1024 | IPC 队列容量（必须与 producer 的 `--ipc-capacity` 一致，SHM 还要一致 `--ipc-max-frame-bytes`） |
| `--max-frame-bytes <usize>` | 131072 | 与 producer 一致 |
| `--events <u64>` | 无 | 收到 N 条后停止（SHM 必需，除非用 `--done-file`） |
| `--done-file <Path>` | 无 | SHM 停止信号：文件存在且队列空时停止 |
| `--ready-file <Path>` | 无 | subscriber 就绪后写该文件；gateway 用 `--ipc-ready-file` 等待 |
| `--timeout-secs <u64>` | 60 | 接收循环硬截止；超时计为错误（非零退出） |
| `--no-dedup` | 关 | 关闭 event_id 去重 |
| `--compression <snappy\|zstd\|uncompressed>` | snappy | Parquet 压缩 |
| `--report-file <Path>` | 无 | 额外输出格式化 JSON 报告 |

stdout 为单行 JSON：`transport/endpoint/received/missing_events/transport_gaps/events_stored/duplicates_skipped/raw_rows_written/rows_written/files_written/tables/transport_errors/storage_errors/first_error/stop_reason/elapsed_ms/transport_metrics`（`stop_reason` 取 `closed | event_limit | done_file | timeout | transport_error`）。
- 传输层 `missing_before > 0` 计入 `transport_gaps/missing_events` 并 `tracing::warn!`（不静默），收到的事件仍按 id 去重写入；不伪造额外市场事件。
- `Err(IpcError::Closed)` 为 UDS 正常结束；其他 transport 错误计入 `transport_errors` 并以非零退出码结束。
- 结束前 `store.flush()`；`storage_errors > 0` 或 `transport_errors > 0` 时以非零退出码结束（错误信息在 stderr；报告仍尽力输出）。

## 5. 端到端验收测试

`rust/apps/storage-sink/tests/end_to_end.rs`（4 个测试，真实双进程，无网络）：
1. **UDS 链路 + 二轮回放去重**（`uds_gateway_to_storage_sink_e2e_and_dedup_replay`）：测试启动 `storage-sink`（bind socket、写 ready-file），进程内调用 `market_gateway::run_replay_with_ipc` 回放 `fixtures/p2/binance_usdm`（330 事件）并通过 UDS 发布；断言 gateway `ipc.published=330, dropped=0, publish_errors=0, conversion_errors=0`、sink `received=330, events_stored=330, duplicates_skipped=0, raw_rows_written=330, stop_reason="closed", missing_events=0, transport_gaps=0, transport_errors=0, storage_errors=0`；再通过 `quant-storage` reader 对照 raw 层推导期望并验证各表行数（raw 330、orderbook_snapshots 1、snapshot levels 2000、orderbook_deltas 130、delta levels 10796、trades 184、funding 15，其余表为 0）与 trades 文件分区路径（`venue=binance/market_type=LINEAR_PERPETUAL/symbol=BTC-USDT`）；随后对同一 root 再经 UDS 回放一轮，断言 `received=330, events_stored=0, duplicates_skipped=330, raw_rows_written=0, rows_written=0, files_written=0` 且全部表行数不变。
2. **SHM 链路**（`shm_gateway_to_storage_sink_e2e`）：`storage-sink --transport shm --endpoint qipc_sink_<suffix> --capacity 512 --events 330 --ready-file ...` 先创建 subscriber 并写 ready-file，测试进程调用 `run_replay_with_ipc`（SHM，capacity 512 / max-frame 131072）发布；断言 gateway `ipc.published=330, dropped=0, publish_errors=0`、sink `received=330, events_stored=330, stop_reason="event_limit"`，落盘表行数与 UDS 路径一致。
3. **参数校验**（`sink_rejects_invalid_arguments`）：`--transport shm` 且 `--events`/`--done-file` 均缺省报错退出（stderr 含 `shm has no peer-close signal`）；`--capacity 0` 报错退出（stderr 含 `--capacity`）。
4. **帧大小校验**（`sink_compression_and_report_file_smoke`）：`--max-frame-bytes 16` 非法值以非零退出码结束（stderr 含 `max_frame_bytes`/`frame`）。

## 6. 已知限制

- 交易所适配器（quant-binance/quant-hyperliquid）目前只产出 snapshot/delta/trade/funding/connection_state/gap；`OpenInterestEvent`/`LiquidationEvent`/`InstrumentMetadataEvent` 已在事件模型与存储层完整支持并经测试覆盖，但真实适配器尚未订阅/解析 OI、清算与 metadata（P4-TODO 登记）。
- raw 层是 `EventEnvelope` JSON，不是交易所原始帧（见 3.2）。
- 去重索引在 `open()` 时全量扫描已有 parquet 的 `event_id`，适合研究/中等规模；超大数据集需要增量索引/manifest（P4-TODO）。
- 单写者模型（一个 `ParquetStore` 实例对应一个 root），未实现多进程并发写同一分区；文件名为时间戳+计数器，跨进程并写可能冲突（P4-TODO）。
- schema evolution 仅支持新增可空列；不支持自动重命名/类型变更/重写迁移。
- DuckDB 依赖首次构建需从网络下载预编译库（`download-lib`）；离线构建需预热 cargo 缓存或改为系统库。MSRV 因 arrow/parquet/duckdb 声明为 1.88（已同步 workspace `rust-version`，但未在 1.88 编译器实测，P4-TODO）。
- 性能/容量：单文件按缓冲区 flush 写出，未做 row-group 调优/压缩比/内存上限压测；基准见 `docs/p4/BENCH.md`，仅本机样本。
