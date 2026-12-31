# P4 开放式 TODO（需用户确认或被环境阻塞的事项）

> 本文件记录 P4「数据底座」阶段**未自动执行**的事项：需要用户逐项确认、或受当前环境/阶段范围限制而无法在本轮闭环的内容，均在此登记，避免被静默忽略。
> 已完成内容与实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.4、`docs/p4/DESIGN.md`、`docs/p4/BENCH.md`。

## A. 需要用户确认后才能执行（本轮按要求跳过）

| ID | 事项 | 当前状态 | 需要用户确认什么 |
| --- | --- | --- | --- |
| P4-TODO-01 | 将 P3 + P4 提交推送到远端分支 `feature/rust-quant-engine` | 本地提交（见 `git log`），**未 push**；`main` 保持不动 | 是否允许推送开发分支；是否需要开 PR |
| P4-TODO-02 | 是否合并进 `main` 或打 tag | 未执行任何合并/打标 | 合并时机与目标分支策略 |
| P4-TODO-03 | GitHub Actions 远端实跑（`rust-arm64` on `macos-14`） | 仅本机 macOS 26.5.2 ARM64 验证；P4 新增 `quant-storage`（arrow/parquet/duckdb）、`storage-sink` 双进程 e2e；duckdb 首次构建需从网络下载预编译库，runner 上未验证 | 是否推送后观察远端 CI；若 runner 下载受限，是否允许预缓存/换系统 libduckdb/仅在本地跑 DuckDB 测试 |
| P4-TODO-04 | MSRV 声明与实测 | 因 `arrow 60.3.0`/`parquet 60.3.0`/`duckdb 1.20001.0` 声明 `rust-version = 1.88`，workspace `rust-version` 已从 `1.85` 调整为 `1.88`；仍在 `rustc 1.101.0` 实测，未在 1.88 编译器实测（承 P2-TODO-04/P3-TODO-04） | 是否补 MSRV 1.88 CI job 验证并固定工具链，或维持当前声明 |
| P4-TODO-05 | 长时/大数据量 soak（>24h 或百万级事件、磁盘与内存上限） | 仅做 13 条样例、P2 fixture 330/245 条回放与 Criterion 小批量基准；未做大文件/多文件/长期写入压测 | 是否允许/需要在本机执行更大规模 soak 及资源预算 |
| P4-TODO-06 | 生产保留/压缩/清理策略 | 每次 flush 生成新 parquet 文件，无合并/compaction 任务；研究/中等规模可用，长期运行会产生大量小文件 | 是否需要 compaction/分区文件合并策略及触发条件（P5+ 研究） |

## B. 环境 / 阶段范围导致未完成

| ID | 事项 | 原因 / 证据 | 后续动作 |
| --- | --- | --- | --- |
| P4-TODO-07 | 交易所适配器产出 OI / 清算 / metadata 事件 | `quant-events` 与 `quant-storage` 已完整支持 `OpenInterestEvent`/`LiquidationEvent`/`InstrumentMetadataEvent` 并通过测试；`quant-binance`/`quant-hyperliquid` 仍只解析 snapshot/delta/trade/funding/connection_state/gap，未订阅 `forceOrder`/`openInterest`/`exchangeInfo` metadata 或 Hyperliquid 对应字段 | 在适配器层增加订阅/解析（含限速与 fixture 录制、官方文档核查）后，事件可经现有 IPC/存储链路自动落盘，无需改存储 schema |
| P4-TODO-08 | raw 层保存交易所原始 wire 帧 | 当前 raw 层保存标准化前的 `EventEnvelope` JSON（可无损还原类型化事件），不保存交易所原始 JSON/text 帧；适配器解析后原帧即丢弃 | 若审计/重放需要原始帧，可在适配器/网关增加 raw-frame 输出或在 `quant-ipc` 旁路原始字节；当前 raw 层已满足“原始/标准化分离”的最低语义 |
| P4-TODO-09 | schema evolution 高级形态 | 仅支持向后兼容的“新增可空列”（v1→v2 演示：trades 新增 `trade_id`），对 future version 拒绝；不支持重命名/类型拓宽/删列/自动重写旧文件 | 随 P5 特征表需求扩展 registry 与迁移工具；现有测试锁定行为 |
| P4-TODO-10 | DuckDB 依赖构建/合规 | `duckdb = 1.20001.0`（MIT）默认 `libduckdb-sys/download-lib` 首次编译需网络下载预编译库，未做离线构建验证；`cargo-deny` 许可证白名单仍未接入（P0 遗留） | CI 预缓存或改用系统库；引入 `cargo-deny` 时核验新增传递依赖许可证（arrow/parquet/duckdb 等） |
| P4-TODO-11 | 多写者并发写同一 root | 单 `ParquetStore` 实例单线程写入；未加文件锁；跨进程并发写同一分区可能因文件名/去重索引产生竞争 | 若需要多进程写入，按（venue/market_type/symbol/date/hour）做 writer 分片或加租约/锁；当前由单一 `storage-sink` 进程消费 IPC 写入 |
| P4-TODO-12 | Linux / Windows 跨平台验证 | 仅在 macOS 26.5.2 ARM64 实跑；分区路径、DuckDB 预编译库、Parquet 互操作在 Linux 未验证 | 在 Linux runner 跑 `cargo test --workspace` 与 pytest 互操作测试 |
| P4-TODO-13 | 从 raw 重建 standardized / compaction 的 CLI 工具 | 库已暴露 `read_raw_envelopes`；尚无独立 CLI 做离线重新标准化或合并小文件 | 随 P5 数据管线按需补 `storage-tool`/`replay-engine` |
| P4-TODO-14 | 与 Python 旧 Parquet 布局统一 | Python `storage/parquet_store.py` 使用 `exchange=/symbol=<base>-<quote>-<market_type>/date=`；P4 Rust 使用 `venue=/market_type=/symbol=<base>-<quote>/date=/hour=`；两套目录并存，DuckDB 均可读但列值不同（exchange vs venue；symbol 值含/不含 market_type） | P5 前决定统一命名或提供兼容视图/迁移脚本 |

## C. 前序阶段遗留（仍然有效）

| ID | 事项 | 说明 |
| --- | --- | --- |
| P3-TODO-06 | ~~`market-gateway` 接入 IPC 输出~~ | **已解决（P4）**：新增 `--ipc-transport ring|shm|uds` 等参数、`IpcSummary` 与 ring/shm/uds 集成测试；见 `docs/p4/DESIGN.md` §2 |
| P3-TODO-07 | iceoryx2 `kill -9` 崩溃恢复验证 | 仍有效 |
| P3-TODO-08 | Linux 验证 | 仍有效（与 P4-TODO-12 合并处理） |
| P3-TODO-09 | SHM 对端关闭不可检测 / 尾部丢弃不可见 | 仍有效（`storage-sink` 用 `--events`/`--done-file` 显式停止） |
| P3-TODO-10 | UDS 单连接无重连 | 仍有效 |
| P3-TODO-11 | `quant-ipc` 无 tokio 异步适配 | 仍有效；网关消费端为 tokio，但 IPC publish 是非阻塞同步调用（未阻塞读循环），异步适配未做 |
| P3-TODO-12 | SignalGate 跨所联动 | 仍有效 |
| P3-TODO-13/14 | 大快照 codec 与 UDS 延迟优化候选 | 仍有效；P4 未改 codec |
| P2-TODO-12/13/14 | Hyperliquid coin 规范化、多 symbol 快照串行/重连退出码、quant-gateway bench/tests/tracing | 仍有效（P4 仅扩展 market-gateway IPC，未改 quant-gateway） |
| P2-TODO-05 | 真实公开行情长时在线 soak | 仍有效 |

## D. 验证方式

- 每次改动 `quant-storage`/`quant-events`/`market-gateway`/`storage-sink` 后检查本文件是否需要更新；A 类条目须经用户确认后再执行。
- 本文件不作为跳过测试的借口：P4 的存储 roundtrip（全部 10 类事件 + raw）、去重与跨重启去重、回放一致性、schema evolution（v1→v2 兼容、v99 拒绝）、DuckDB 查询、Python DuckDB 互操作、gateway→IPC→sink 双进程端到端（UDS/SHM）均真实运行并通过，见 `docs/RUST_MIGRATION_PLAN.md` §9.4。
