# P4 数据底座基准实测报告

> 本文件记录 P4「Arrow/Parquet 数据底座 + market-gateway IPC 接入」的**真实测量结果**（非估算、非占位），由 `rust/crates/quant-storage/benches/storage_bench.rs`、`ingest` 示例与 `storage-sink` 端到端测试在本机 macOS ARM64 上执行产出。
> 设计与语义说明见 `docs/p4/DESIGN.md`，验收总表见 `docs/RUST_MIGRATION_PLAN.md` §9.4，待确认/后续事项见 `docs/p4/TODO.md`；IPC transport 本身的吞吐/延迟基准见 `docs/p3/BENCH.md`（P4 未修改 transport 实现）。

## 1. 环境

| 项 | 值 |
| --- | --- |
| 机器 | Apple M1 Pro，32 GB（`34359738368` bytes），ARM64 |
| 系统 | macOS 26.5.2（build `25F84`） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，host `aarch64-apple-darwin` |
| 构建 | `--release`（Criterion bench profile 继承 release 优化；端到端测试另以 `--release` 复跑） |
| 分支 | `feature/rust-quant-engine`（本地提交，未推送） |
| 测量日期 | 2026-12-31 |
| 负载 | 本机同一会话内执行，未做 CPU 绑核/空闲隔离；Criterion 每组 `sample_size = 20`，warm-up 1 s / measure 2 s；文件 I/O 使用系统临时目录（APFS） |

## 2. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd rust

# 5 项 Criterion 基准（约 15 秒）
cargo bench -p quant-storage --bench storage_bench -- --warm-up-time 1 --measurement-time 2

# 13 事件 JSONL -> Parquet（raw + 标准化双写，19 文件 32 行）
cargo run --release -p quant-storage --example ingest -- \
  --input ../fixtures/p4/sample_events.jsonl --root /tmp/p4_ingest_bench

# 端到端：market-gateway replay -> quant-ipc(UDS/SHM) -> storage-sink -> Parquet
# （真实双进程、无网络；4 个测试，含 330 事件两轮 UDS 回放去重 + SHM 330 事件 + 参数校验）
cargo test -p storage-sink --test end_to_end
cargo test --release -p storage-sink --test end_to_end

# Python 侧 DuckDB 互操作（读取 fixtures/p4/parquet_sample）
uv run --no-sync pytest tests/test_rust_parquet_interop.py -q
```

说明：`storage_bench` 使用 Criterion `sample_size(20)`，覆盖 event_id 计算、单条 `TradeTick` 标准化（`convert_envelope` 与 `build_batch` 分开/合并）以及 1000 条 trade 的「append → flush 写 Parquet → 读回」整链路。`end_to_end` 中 UDS/SHM 均为真实跨进程边界（sink 为独立二进制，gateway 回放库在同进程驱动）。

## 3. `quant-storage` Criterion 实测

| 基准 | 含义 | 实测区间（95% CI） | 中位估计 | 折合吞吐 |
| --- | --- | --- | ---: | --- |
| `event_id/trade_tick` | 对单条 `EventEnvelope`（TradeTick）计算确定性 128-bit FNV-1a `event_id` | 489.01 – 491.81 ns | **490.22 ns** | ≈2.04 M events/s |
| `standardize_trade/convert_envelope_only` | `convert_envelope`：校验 + 时钟解析 + 行结构生成（不含 Arrow 批构建） | 1.5724 – 1.5760 µs | **1.5742 µs** | ≈635 k events/s |
| `standardize_trade/build_batch_from_rows` | 把已转换行构建为 `RecordBatch`（Arrow 列构建，不含转换） | 2.8329 – 2.8923 µs | **2.8581 µs** | ≈350 k events/s |
| `standardize_trade/convert_envelope_and_build_batch` | 单条 TradeTick 从 `EventEnvelope` 到可写 `RecordBatch` 的完整标准化路径 | 5.6471 – 5.6573 µs | **5.6523 µs** | ≈177 k events/s |
| `write_read_1000_trades/append_flush_read_trades` | 1000 条 trade 批量追加、flush 落盘（temp+rename 原子写）、再读回 | 5.7421 – 5.7853 ms | **5.7635 ms** | **172.85 – 174.15 Kelem/s**（≈173.5k） |

要点：

- **单个事件路径**：`event_id` ≈0.49 µs、转换 ≈1.57 µs、Arrow 批构建 ≈2.86 µs、合并 ≈5.65 µs，量级远低于网络/交易所侧到达间隔，研究/中等规模行情落盘不是瓶颈。
- **整链路写读**：1000 条 trade 从 append 到 flush+读回约 5.76 ms（≈173.5k events/s，含 Parquet 编码、Snappy 压缩、文件原子写与读回解码）；该吞吐与单事件转换/批构建开销一致（1000 × 5.65 µs ≈ 5.65 ms 转换 + 构建本身已占主要部分）。
- **run-to-run 差异**：同一机器上一轮（前一提交态）测得 `event_id` ≈502–517 ns、`convert_envelope_only` ≈1.63 µs、`build_batch_from_rows` ≈2.92–2.94 µs、`convert+build` ≈5.74–6.06 µs、`write_read_1000_trades` ≈5.93–5.97 ms（≈167–169 Kelem/s）；本轮 Criterion 报告为改善约 2–5%。两次运行差异在 2–5% 内，属本机未隔离环境的正常波动，不应解读为代码优化结论。
- **样本/离群**：每组仅 20 样本（`sample_size(20)`），`event_id` 与 `build_batch_from_rows` 各检出 2 个离群点（high mild/severe），置信区间已体现；结果用于量级判断，不作精确 SLA。

## 4. `ingest` 示例实测

```text
$ cargo run --release -p quant-storage --example ingest -- \
    --input ../fixtures/p4/sample_events.jsonl --root /tmp/p4_ingest_bench
{"duplicates":0,"events":13,"files":19,"rows":32,"stored":13}
```

- 输入 `fixtures/p4/sample_events.jsonl` 共 13 条 `EventEnvelope`（覆盖 snapshot/delta/trade/funding/candle/gap/OI/liq/metadata/connection_state，含跨日与多 venue）。
- 输出：13 事件全部存储（`stored=13`、`duplicates=0`），生成 19 个 Parquet 文件（raw 4 个 + 标准化 15 个，按 venue/market_type/symbol/date/hour 分区切分；global connection_state 落在 `venue=_global/market_type=_none/symbol=_global`），`rows=32` 为 raw 层 13 行 + 标准化层 19 行（标准化 19 行含 snapshot 4 档、delta 2 档等子行）。
- 对同一 root 重跑时 `duplicates=13`、`stored=0`，验证跨重启去重索引生效。
- 该样例目录已固化到 `fixtures/p4/parquet_sample/`（19 文件，112K），供 Python `tests/test_rust_parquet_interop.py` 7 项 DuckDB 互操作测试使用。

## 5. 端到端链路实测（gateway → IPC → storage-sink → Parquet）

| 场景 | 规模 | 结果 | 说明 |
| --- | --- | --- | --- |
| UDS 两轮回放（`uds_gateway_to_storage_sink_e2e_and_dedup_replay`） | 330 事件 / 轮 | gateway `published=330, dropped=0, publish_errors=0, conversion_errors=0`；第一轮 sink `received=330, events_stored=330, duplicates_skipped=0, raw_rows_written=330, stop_reason="closed", missing_events=0, transport_gaps=0, transport_errors=0, storage_errors=0`；第二轮 `received=330, events_stored=0, duplicates_skipped=330, raw_rows_written=0, rows_written=0, files_written=0` | 第一轮落盘：raw 330、orderbook_snapshots 1、snapshot levels 2000、orderbook_deltas 130、delta levels 10796、trades 184、funding 15（其余表为 0；标准化层合计 13,126 行）；表行数与由 raw 层事件推导的期望逐表一致，trades 文件路径包含 `venue=binance/market_type=LINEAR_PERPETUAL/symbol=BTC-USDT` |
| SHM 回放（`shm_gateway_to_storage_sink_e2e`） | 330 事件 | gateway `published=330, dropped=0, publish_errors=0`；sink `received=330, events_stored=330, stop_reason="event_limit"`，落盘行数与 UDS 路径一致 | capacity 512 / max-frame 131072（SHM 预分配随 capacity×frame 增长，测试用小容量避免大内存占用） |
| 端到端测试墙钟耗时 | 4 个测试（含上述 2 轮 UDS + 1 轮 SHM + 2 个参数校验） | debug：约 0.62–0.65 s；release：约 0.17 s（`cargo test --release -p storage-sink --test end_to_end` 测试执行段） | 含子进程启动、ready-file 握手、socket/SHM 建立、Parquet 落盘与读回校验；非隔离基准，仅供参考 |
| 稳定性 | — | debug 模式连跑 3 次均 4/4 通过；release 模式 4/4 通过 | 覆盖 ready-file 握手与双进程时序 |

说明：端到端测试中的 gateway 回放固定交付 330 事件，未单独测「高事件量持续压测」吞吐；IPC 层吞吐/延迟以 `docs/p3/BENCH.md` 的 20k/100k 事件基准为准，存储层吞吐以 §3 的 Criterion 基准为准。

## 6. 口径与限制

- **单机单次样本**：全部结果来自 Apple M1 Pro / macOS 26.5.2 / APFS 本地临时目录，未隔离 CPU、未关闭后台负载；跨机器/跨文件系统（如 ext4、网络盘）数值会不同。
- **Criterion 配置**：本次按 `--warm-up-time 1 --measurement-time 2` 运行（`storage_bench` 内 `sample_size(20)`），统计为 20 样本的 bootstrap 95% CI；如需更稳结果可加大 warm-up/measurement 时间与 `sample_size`。
- **写读基准的语义**：`append_flush_read_trades` 每轮新建临时 store，1000 条 trade 经 `append_envelopes` 触发 flush（或显式 `flush`）后 read 回，含 raw 层与标准化层写读；不含 DuckDB 查询开销。DuckDB 查询在集成测试与 Python 互操作测试中做**正确性**验证，未做查询吞吐基准。
- **首次构建成本**：`duckdb = 1.20001.0` 默认通过 `libduckdb-sys/download-lib` 下载预编译库，首次编译需网络且耗时明显（本机首次 workspace 编译约数分钟）；后续增量构建不重复下载。该成本计入构建而非运行期性能。
- **Decimal 精度**：金额列统一 `Decimal128(38,18)`，高于 18 位小数或超出 38 位整数部分的十进制在转换前被拒绝（`UnsupportedDecimalPrecision`/`DecimalOverflow`），因此基准未覆盖超精度输入路径。
- **raw 层体积**：raw 层按 `EventEnvelope` JSON 存储，体积大于标准化列式存储；本报告未测压缩比（P4-TODO 登记 compaction/保留策略）。
- **文件数**：每次 flush 对每个「表 × 分区」生成 1 个文件（文件名含 unix_nanos+counter，原子临时文件 rename）；细粒度 flush 会放大文件数，高吞吐生产需按批次控制 flush 频率（见 `docs/p4/TODO.md`）。
- **IPC 参数**：端到端测试使用 capacity 512/1024、max-frame 131072；更大队列/帧大小不在本次实测范围（SHM 预分配内存随二者乘积增长）。
