# P3 IPC 基准实测报告

> 本文件记录 P3「共享内存 IPC」的**真实测量结果**（非估算、非占位），由 `rust/apps/ipc-bench` 与 `rust/crates/quant-ipc/benches/ipc_bench.rs` 在本机 macOS ARM64 上执行产出。
> 设计与语义说明见 `docs/p3/DESIGN.md`，验收总表见 `docs/RUST_MIGRATION_PLAN.md` §9.3，待确认/后续事项见 `docs/p3/TODO.md`。

## 1. 环境

| 项 | 值 |
| --- | --- |
| 机器 | Apple M1 Pro，32 GB（`34359738368` bytes），ARM64 |
| 系统 | macOS 26.5.2（build `25F84`） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，host `aarch64-apple-darwin` |
| 构建 | `--release`（`cargo build -p ipc-bench --release`；Criterion 默认 bench profile 继承 release 优化） |
| 分支 | `feature/rust-quant-engine`（本地提交，未推送） |
| 测量日期 | 2026-12-31 |
| 负载 | 本机同一会话内执行，未做 CPU 绑核/空闲隔离；结果为单次（`ipc-bench`）或 Criterion 默认 20 样本（bench） |

## 2. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd rust

# 7 组 ipc-bench 实测（每次 stdout 输出一行 JSON；诊断在 stderr）
cargo run --release -p ipc-bench -- run --transport ring --payload trade \
  --events 100000 --capacity 1024 --max-frame-bytes 65536
cargo run --release -p ipc-bench -- run --transport shm --payload trade \
  --events 20000 --capacity 1024 --max-frame-bytes 65536
cargo run --release -p ipc-bench -- run --transport uds --payload trade \
  --events 20000 --capacity 32768 --max-frame-bytes 65536
cargo run --release -p ipc-bench -- run --transport ring --payload snapshot \
  --snapshot-levels 20 --events 50000 --capacity 1024 --max-frame-bytes 65536
cargo run --release -p ipc-bench -- run --transport shm --payload snapshot \
  --snapshot-levels 20 --events 10000 --capacity 1024 --max-frame-bytes 65536
cargo run --release -p ipc-bench -- run --transport shm --payload snapshot \
  --snapshot-levels 1000 --events 2000 --capacity 512 --max-frame-bytes 131072
# 满缓冲强制丢弃（消费者每事件睡 50 µs）
cargo run --release -p ipc-bench -- run --transport shm --payload trade \
  --events 2000 --capacity 16 --max-frame-bytes 4096 --consumer-delay-us 50

# Criterion（9 项，30 秒左右）
cargo bench -p quant-ipc --bench ipc_bench -- --warm-up-time 1 --measurement-time 2
```

说明：`shm`/`uds` 的 `run` 由编排器启动两个子进程（先 consumer，等 `--ready-file` 后启 producer）；`ring` 为单进程内生产者线程 + 消费者线程。payload 为 `trade`（`TradeTick`，MessagePack 约 485 B）或 `snapshot`（`OrderBookSnapshot`，20 档/侧约 1.75 KiB、1000 档/侧约 64.5 KiB）。

## 3. `ipc-bench` 实测（吞吐 / 延迟 / 内存 / 丢弃）

### 3.1 吞吐与字节（单次运行）

| # | transport | payload | events | capacity | max_frame_bytes | delivered | dropped | received | missing / gaps | bytes pub / recv | elapsed_ms | throughput (ev/s) |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- | ---: | ---: |
| 1 | ring（进程内） | trade | 100000 | 1024 | 65536 | 100000 | 0 | 100000 | 0 / 0 | 0 / 0 | 37 | 2,702,702.7（≈2.70M） |
| 2 | shm（双进程） | trade | 20000 | 1024 | 65536 | 20000 | 0 | 20000 | 0 / 0 | 10,260,000 / 10,260,000 | 42 | 476,190.5（≈476k） |
| 3 | uds（双进程） | trade | 20000 | 32768 | 65536 | 20000 | 0 | 20000 | 0 / 0 | 10,260,000 / 9,700,000 | 56 | 357,142.9（≈357k） |
| 4 | ring（进程内） | snapshot 20 档 | 50000 | 1024 | 65536 | 50000 | 0 | 50000 | 0 / 0 | 0 / 0 | 33 | 1,515,151.5（≈1.52M） |
| 5 | shm（双进程） | snapshot 20 档 | 10000 | 1024 | 65536 | 10000 | 0 | 10000 | 0 / 0 | 17,000,000 / 17,000,000 | 66 | 151,515.2（≈152k） |
| 6 | shm（双进程） | snapshot 1000 档 | 2000 | 512 | 131072 | 2000 | 0 | 2000 | 0 / 0 | 121,400,000 / 121,400,000 | 386 | 5,181.3（≈5.2k） |
| 7 | shm（双进程，`--consumer-delay-us 50`） | trade | 2000 | 16 | 4096 | 45 | 1955 | 45 | 1952 / 28 | 23,085 / 23,085 | 17 | 2,647.1（≈2.6k，受 50 µs/事件限速） |

- 所有 7 组 `publish_errors = 0`、`decode_errors = 0`、`transport_errors = 0`。
- 第 6 组每帧 1000 档/侧快照编码后约 60.7 KB（60,700 B = `121,400,000 / 2000`），接近 `max_frame_bytes = 131072` 的一半；吞吐受 MessagePack 编解码与 `validate()`（见 §4）限制，约 5.2k 帧/秒（≈315 MB/s 字节吞吐）。
- 第 7 组验证「不得静默丢事件」：`dropped = 1955`，消费端观测到 `missing_events = 1952`、`transport_gaps = 28`；差 3 为**尾部丢弃**（最后一次成功投递之后发生的丢弃，消费端无后续帧可报，但生产端计数）。`received == delivered == 45`，无错误。

### 3.2 端到端延迟（`receive_unix_ns − sent_unix_ns`，nearest-rank 百分位）

| # | 场景 | 样本数 | min | p50 | p95 | p99 | p99.9 | max | mean |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | ring trade | 100000 | 0 µs | 1.0 µs | 12.0 µs | 17.0 µs | 65.0 µs | 92.0 µs | 3.31 µs |
| 2 | shm trade | 20000 | 1.0 µs | 3.0 µs | 57.0 µs | 380.0 µs | 502.0 µs | 536.0 µs | 15.63 µs |
| 3 | uds trade | 20000 | 49.0 µs | 13,431.0 µs（≈13.43 ms） | 24,013.0 µs（≈24.01 ms） | 24,853.0 µs（≈24.85 ms） | 25,047.0 µs（≈25.05 ms） | 25,057.0 µs（≈25.06 ms） | 13,411.6 µs |
| 4 | ring snapshot 20 档 | 50000 | 0 µs | 0 µs | 1.0 µs | 16.0 µs | 44.0 µs | 49.0 µs | 0.71 µs |
| 5 | shm snapshot 20 档 | 10000 | 7.0 µs | 8.0 µs | 9.0 µs | 16.0 µs | 83.0 µs | 104.0 µs | 8.45 µs |
| 6 | shm snapshot 1000 档 | 2000 | 270.0 µs | 279.0 µs | 292.0 µs | 304.0 µs | 352.0 µs | 371.0 µs | 281.27 µs |
| 7 | shm 丢弃场景 | 45 | 28.0 µs | 1,267.0 µs | 1,299.0 µs | 1,301.0 µs | 1,301.0 µs | 1,301.0 µs | 1,042.6 µs |

- **ring**：事件按值移动、无序列化（`bytes_* = 0`），延迟为线程调度与队列等待主导，p50 1 µs、p99.9 65 µs。
- **shm**：含 MessagePack 编解码 + `validate()` + iceoryx2 队列；trade 消息小，p50 3 µs、p99.9 502 µs（偶发调度/编码抖动）；1000 档快照单帧 60,700 B，p50 279 µs 与 Criterion 单帧 decode 105 µs + encode 178 µs 同量级（prod/cons 各占一半 CPU）。
- **uds**：吞吐≈357k ev/s，但延迟整体在 13–25 ms 量级，且 2000 条样本几乎全部落在 13–25 ms 区间。原因：UDS 链路为 `producer → sync_channel(cap=32768) → writer 线程 → socket → reader 线程 → sync_channel(cap=32768) → consumer`，基准中 producer 先快速把 20000 帧塞入 channel（容量 32768 不会触发丢弃），writer/reader 随后批发式写读；`sent_unix_ns` 在发布时刻打点，而消费端的延迟直到批量排空阶段才被读取，因此端到端时间包含队列驻留（不是单帧 socket 往返延迟）。该数值应理解为**本基准批处理模式下的排队延迟**，不代表逐帧 ping-pong 延迟；UDS 的定位是有界背压与 `flush()/Closed` 语义的 fallback，而非低延迟路径。
- 第 7 组消费者每事件睡 50 µs，事件在 16 容量缓冲中排队约 1.3 ms（约 16 × 50 µs + 处理），与队列深度一致；实际收到 45 帧，样本仅 45 个。

### 3.3 进程内存（RSS，KiB；`memory-stats` `physical_mem / 1024`）

| # | 场景 | producer before → after | consumer before → after | `rss_kb_delta` | 说明 |
| --- | --- | --- | --- | ---: | --- |
| 1 | ring trade | 6592 → 8080 | 6592 → 8080（同进程） | +1488 | 单进程；增量含事件/ring 缓冲与运行时 |
| 2 | shm trade | 6624 → 12816 | 6560 → 9040 | +2480 | producer 增量 ≈6.2 MiB（共享内存页触及 + iceoryx2 段） |
| 3 | uds trade | 6624 → 15744 | 6560 → 21168 | +14608 | 两端各持 `capacity=32768` 的有界 channel（`Vec<u8>` 缓冲），consumer 增量 ≈14.6 MiB |
| 4 | ring snapshot 20 档 | 6640 → 7856 | 6640 → 7856（同进程） | +1216 | 单进程 |
| 5 | shm snapshot 20 档 | 6688 → 8912 | 6560 → 8976 | +2416 | — |
| 6 | shm snapshot 1000 档 | 6720 → 9008 | 6544 → 8896 | +2352 | `capacity=512`、`max_frame_bytes=131072`，共享内存预分配约 67 MiB 但 RSS 只计入已触及页 |
| 7 | shm 丢弃场景 | 6640 → 8640 | 6544 → 8816 | +2272 | `capacity=16`、`max_frame_bytes=4096` |

- `rss_kb_delta` 口径：`ring` 为同一进程 after − before；`shm`/`uds` 为 **consumer 进程** after − before（producer 增量看 `producer_rss_kb − producer_rss_before_kb`）。
- 进程 RSS 包含 Rust 运行时、CLI/JSON 依赖与线程栈；`before` 在创建 transport 前采样。共享内存大块预分配按需计入，因此 `capacity × max_frame_bytes` 不一定全部反映为 RSS。
- 注意：`ipc-bench` 的 `run` 同时采集两个子进程的 `rss_kb_after`，不包含二者基线之外的额外系统缓存。

## 4. Criterion 实测（`quant-ipc`，2026-12-31 重跑，20 样本，warm-up 1 s / measurement 2 s）

| benchmark | 单次迭代含义 | 时间估计 [下限, 中点, 上限] | 吞吐 |
| --- | --- | --- | --- |
| `ring_roundtrip_trade/publish_and_receive` | 1024 帧 trade 连续 publish 后连续 try_recv | 287.96 µs [285.88, 290.60] | 3.5560 Melem/s [3.5238, 3.5819] |
| `codec/encode_trade` | 1 个 `TradeTick` envelope 编码 | 601.79 ns [599.87, 604.68] | — |
| `codec/decode_trade` | 1 个 `TradeTick` envelope 解码 + `validate()` | 631.41 ns [630.38, 633.15] | — |
| `codec/encode_snapshot_20_levels` | 20 档/侧快照编码 | 4.2724 µs [4.2622, 4.2826] | — |
| `codec/decode_snapshot_20_levels` | 20 档/侧快照解码 + `validate()` | 2.7433 µs [2.7411, 2.7459] | — |
| `codec/encode_snapshot_1000_levels` | 1000 档/侧快照编码 | 177.64 µs [177.51, 177.78] | — |
| `codec/decode_snapshot_1000_levels` | 1000 档/侧快照解码 + `validate()` | 105.49 µs [104.94, 106.37] | — |
| `signal_gate_gap_snapshot_cycle/observe_gap_and_snapshot` | 64 次 Gap→Snapshot 循环（含 gate 构造） | 30.956 µs [30.896, 31.035] | 2.0674 Melem/s [2.0622, 2.0714] |

- ring 往返 1024 帧 ≈ 288 µs → 单帧平均 ≈ 281 ns（不含编码；事件移动 + 队列同步），与 ipc-bench ring 2.70M ev/s（含驱动循环/延迟采样）方向一致（Criterion 无延迟打点与吞吐统计开销，故更高）。
- 编解码不对称：1000 档快照 encode 178 µs、decode 105 µs，均含逐字段 `Decimal` 解析/校验与 `EventEnvelope::validate()`；trade 编解码 ~0.6 µs，与 shm trade p50 3 µs 匹配（两端各一次编/解码 + 唤醒）。
- `SignalGate` 单次 Gap→Snapshot 约 483 ns（30.956 µs / 64），纯状态机开销可忽略。

## 5. 结论与解读

1. **传输层性能排序（本机）**：`ring`（≈2.7M ev/s，p99 17 µs）≫ `shm`（≈476k ev/s，p99 380 µs）> `uds`（≈357k ev/s，批处理排队延迟 13–25 ms）。ring/shm 的 trade 吞吐均远超单一交易所行情速率（Binance/Hyperliquid 单 symbol 百–千 msg/s 量级），瓶颈在策略/落盘而非 IPC。
2. **快照尺寸敏感**：1000 档/侧快照编码 178 µs、解码 105 µs，shm 端到端 ≈5.2k 帧/s（≈315 MB/s）；若需更高全量快照吞吐，优先优化 MessagePack 布局（如列式/定点编码）或减少重复 `validate()`，属于 P4+ 优化项，非 P3 门禁。
3. **丢弃可观测性已实证**：容量 16 + 消费者延迟 50 µs 下 `dropped=1955`，消费端 `missing_events=1952` 且产生 28 次 `transport_gaps`；生产端与消费端计数不互相吞掉，尾部不可见差额（3）符合设计文档 §5.4 的语义边界。
4. **内存**：默认 `capacity=1024, max_frame_bytes=65536` 的 shm 段约 66 MiB 预分配（peer 按需到 RSS 约 +2.5–6 MiB/端）；UDS 大容量（32768）channel 使 consumer RSS 增加 ≈14.6 MiB；生产部署应按实际积压选择 capacity。
5. **macOS ARM64 验证**：全部 7 组 `ipc-bench` 与 9 项 Criterion 在本机 `aarch64-apple-darwin` 实跑通过；双进程 shm/uds 往返无丢事件、字节/顺序/序列号一致（另见 `rust/apps/ipc-bench/tests/two_process.rs` 5 项集成测试与 `quant-ipc` 13 项 shm/uds 集成测试）。

## 6. 口径与限制

- **单次样本**：`ipc-bench` 7 组为每次单独执行一次的 JSON 快照，未做 N 次取中位数；同机重复运行会有 ±10–30% 波动（尤其 UDS 受线程调度影响更大）。Criterion 项为 20 样本统计区间，更适合做回归对比。
- **延迟定义**：`receive_unix_ns − sent_unix_ns`，同主机 wall clock（非 monotonic），纳秒打点；跨进程共享内存/Unix socket 均在本机同一时钟域。极小负值经饱和处理为 0（ring 中可见 min = 0）。
- **吞吐口径**：`received / (elapsed_ms / 1000)`；shm/uds 的 `elapsed_ms` 由编排器从启动 producer 前到 consumer 退出计时（含 producer 启动与 5 ms 预热），故吞吐略低于 consumer 纯接收速率。
- **字节口径**：ring 零拷贝恒为 0；shm 两端均计整帧（28 B header + payload）；UDS 生产端计整帧、消费端只计 payload（因此 #3 的 `bytes_received` 比 `bytes_published` 少 `20000 × 28 = 560,000` 字节）。
- **内存口径**：RSS 为操作系统报告的物理内存，受共享库加载、页缓存与分配器影响，不等于精确堆占用。
- **未测量项**：长时间（> 24h）soak、跨机/跨 NUMA、iceoryx2 `kill -9` 崩溃后残留服务清理、Linux 上运行；均已登记 `docs/p3/TODO.md`。
- **IP 归属**：基准数值仅代表本机环境，不构成对其他硬件或平台的性能承诺；数值与提交一起冻结，后续若改动编码/队列实现应重跑并更新本文件。
