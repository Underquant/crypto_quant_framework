# P4 代码评审报告（数据底座 + market-gateway IPC 接入）

- **评审对象**：本地提交 `217f4f1`（`feat: add Parquet data foundation, storage sink and gateway IPC output (P4)`），叠加 `9481853`（P3）与 `ed3fd55`、`bf565dd`（P2 修复），分支 `feature/rust-quant-engine`，**未推送**（`origin/feature/rust-quant-engine` 仍在 `a2d2065`，`main` 保持 `4363b3e`）。
- **评审方式**：只读评审 + 全量门禁复跑 + 独立核验（Python DuckDB 直读 Rust 写出的 Parquet、ingest 重放去重、双进程 e2e）。评审期间**未修改任何实现源码，未执行 commit/push**。
- **规模**：提交新增约 12,671 行（`quant-storage` 新 crate 约 6,300 行源码 + 3,100 行测试、`storage-sink` 约 840 行、`market-gateway` IPC 接入约 1,270 行、`quant-events` 三类新事件 210 行、Python 互操作测试 303 行、文档与 fixtures）。评审中工作区仅有本报告未跟踪，无并行写入干扰（评审时另一会话未在修改 P4 范围内文件）。

## 1. 总体结论：质量高，无阻断项，具备推送条件

P4 是四个阶段中**交付完整度最高**的一轮：13 张表、raw/standardized 双写、确定性 event_id 去重（含跨重启）、schema evolution、DuckDB 查询、双进程端到端（UDS/SHM）、Python 互操作全部实测通过，且文档（DESIGN/BENCH/TODO）与实测数字一致、限制事项登记诚实。迁移计划对 P4 的验收条款（完整性、去重、回放一致性与 DuckDB 查询测试；至少覆盖 snapshot/delta/trade/funding/OI/liq/metadata/connection_state）逐条满足。

存在 1 项中优先级问题（MSRV 声明仍为假，继承自 P3 且 P4 文档未识别）与少量低优先级问题，均不阻塞推送。

## 2. 门禁实测矩阵（提交 `217f4f1` 快照，2026-12-31）

| 门禁 | 结果 | 备注 |
| --- | --- | --- |
| `cargo fmt --all -- --check` | PASS | |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS | 0 warning |
| `cargo test --workspace --no-fail-fast` | **PASS：310 passed / 0 failed** | 含 quant-storage 40 个集成测试 + 单测 |
| `cargo audit --file rust/Cargo.lock` | PASS，退出码 0 | 0 漏洞；1 条允许告警（chrono 0.4.46 unmaintained，无修复版） |
| `cargo bench -p quant-storage --bench storage_bench --no-run` | PASS | Criterion 5 项实测复现（见 §3） |
| `cargo test --release -p storage-sink --test end_to_end` | PASS，**4/4**，执行段 0.17 s | 真实双进程 UDS/SHM + 参数校验 |
| `maturin develop`（PyO3 重编）+ `pytest tests/ -q -m "not live"` | PASS：**638 passed, 8 deselected** | 631 基线 + 7 个新互操作测试；重编后无 parity 回退 |
| `mypy .` | **883 errors / 94 files** | 与 P1/P3 基线完全一致，无回退 |
| `ingest` 示例（同 root 二次执行） | 13 stored → 重放 `duplicates=13, stored=0` | 跨重启去重独立复现 |
| Python DuckDB 直读 `fixtures/p4/parquet_sample` | PASS | hive 分区列、Decimal128(38,18) 精确、raw 13 类 kind 齐全、trades event_id 3/3 唯一、跨日分区正确（11-14 22 时 → 11-15 00 时） |
| 环境审计 | PASS | `storage-sink`/`market-gateway`/`quant-storage` 仅读 `RUST_LOG`；无 unsafe（workspace `forbid`） |

### Criterion 基准复现（对比 `docs/p4/BENCH.md`）

| 基准 | BENCH.md 中位 | 本次实测 |
| --- | ---: | ---: |
| `event_id/trade_tick` | 490.22 ns | 493.54 ns |
| `convert_envelope_only` | 1.5742 µs | 1.5861 µs |
| `build_batch_from_rows` | 2.8581 µs | 2.8512 µs |
| `convert_envelope_and_build_batch` | 5.6523 µs | 5.6953 µs |
| `write_read_1000_trades` | 5.7635 ms | 6.18 ms（CI 区间 5.87–6.55 ms，本机波动内） |

全部在 BENCH.md 披露的 2–5% 波动范围内，测量口径可信。

### 端到端链路验收（与 BENCH.md §5 逐项一致）

UDS 两轮回放：第一轮 `published=330, received=330, events_stored=330, duplicates_skipped=0, stop_reason="closed"`；第二轮 `events_stored=0, duplicates_skipped=330, files_written=0`。落盘行数断言（raw 330、snapshots 1、snapshot levels 2000、deltas 130、delta levels 10796、trades 184、funding 15）由测试锁死并通过。SHM 链路 330/330、`stop_reason="event_limit"`。

## 3. 分级问题清单

### P4-M01（中，继承自 P3-M01 且未修复）：workspace `rust-version = "1.88"` 仍被证实为假

- **证据**：`rust/Cargo.toml:22` 声明 `rust-version = "1.88"`；但 `iceoryx2 0.11.0`（`quant-ipc` 的非可选依赖，共享内存后端）在 registry manifest 中声明 `rust-version = "1.89"`（`~/.cargo/registry/src/.../iceoryx2-0.11.0/Cargo.toml:14`，本次评审再次核实）。
- **后果**：任何 1.88 工具链在解析依赖时即拒绝构建整个 workspace。`docs/RUST_MIGRATION_PLAN.md` §9.4 与 `docs/p4/TODO.md` P4-TODO-04 将 1.85→1.88 的调整归因于 arrow/parquet/duckdb（三者确实声明 1.88，已核实），但**未识别 iceoryx2 才是真正的下限**。
- **修复建议**：workspace `rust-version` 提升为 `1.89`，并在 P4-TODO-04 注明依据；CI 用 stable 工具链所以不受影响，但声明应可证为真。（P3-M03 类似：声明要么实测、要么以依赖图最严格者为准。）

### P4-M02（低中）：`storage-sink` 末尾 flush 失败时丢失 JSON 汇总，与设计文档不符

- `rust/apps/storage-sink/src/main.rs:338`：`let report = store.flush().map_err(|e| e.to_string())?;` —— flush 失败时 `run()` 直接返回 `Err`，`main` 只打印 stderr 错误并返回失败退出码，**stdout 的单行 JSON 汇总不会输出**。
- `docs/p4/DESIGN.md` §4 明确承诺“错误信息在 stderr；**报告仍尽力输出**”。当前实现只在 append/recv 阶段的错误上尽力输出，末尾 flush 失败则整体放弃。
- **修复建议**：捕获 flush 错误，折叠为 `storage_errors += 1` 与 `first_error` 后仍打印 summary（下游可用 JSON 观测已写入的部分）；flush 失败的已缓冲数据语义（组保留缓冲、可重试）已在 writer 中保证，不会产生半文件。

### P4-M03（低）：`storage-sink` storage append 失败后直接 break，剩余队列事件静默放弃

- `main.rs:292-302`：`append_envelope` 出错即 `break`，队列中尚未读取的事件既未消费也未计数（`received` 停止增长），只有 `transport_metrics` 侧不受影响。fail-fast 可接受（exit 非零、`first_error` 记录首错），但“丢了多少条”不可观测。
- **建议**：break 后排空计数（不落盘）或在 summary 增加 `abandoned_unread` 字段；至少在 DESIGN 中披露该行为。

### P4-I01（信息）：IPC 发布端逐事件深拷贝

- `rust/apps/market-gateway/src/ipc.rs:384`：`envelope_from_event(sequence, event.clone())` 对每个事件克隆完整 payload。千档快照场景下每次发布克隆约 2000 个 Price/Quantity。当前吞吐（BENCH 实测 330 事件级）无感，高吞吐前可改为借用转换或 `Arc`。

### P4-I02（信息）：文件名计数器跨重启归零

- `writer.rs:374-379`：`file_counter` 仅存内存，重启后从 0 重新计数；与 `unix_nanos` 联合保证实践上不冲突，但**跨进程并发写同一分区**仍可能同 nanosecond 撞名（已登记 P4-TODO-11，多写者模型明确不在本期范围）。

### P4-I03（信息）：`--events` 停止条件把重复事件计入 received

- 第二轮回放时 `received` 计入 duplicates（330），故 `--events 330` 在去重开启时仍按“收到 330 条”停止而非“落盘 330 条”。e2e 测试即按此语义工作；如需区分可加 `--stored-events` 停止条件（登记即可，不阻塞）。

## 4. 逐模块审查结论（均为正面确认）

- **`event_id.rs`**：128-bit FNV-1a 全部字段长度前缀/标签前缀，无拼接歧义；明确排除 `receive/processing/monotonic` 与 envelope `sequence`；Decimal 以 normalize 后字符串参与哈希（`42000.50` 与 `42000.5` 同 id）；10 个变体的哈希材料齐全，测试覆盖本地时钟不变性、payload 变化、跨 venue/时戳区分。
- **`decimal.rs`**：`Decimal128(38,18)` 精确转换；normalize 后 scale > 18 拒绝（不静默舍入）、`|scaled| ≥ 10^38` 拒绝；读回经 `try_from_i128_with_scale` 再验 mantissa 边界；测试含 max-mantissa 边界值（18 位小数正好 79228162514.264337593543950335）。
- **`convert.rs`**（1,671 行）：`convert_envelope` 先 `validate()` 再 `ensure_storable_decimals` 再产出行——所有可失败步骤发生在缓冲与标记已见之前，无半写状态；时基解析顺序（payload exchange > envelope exchange > receive 兜底，Candle/Gap 无 payload 时基）与文档一致；13 张表的 `build_batch` 逐列构建，类型与 schema 锁死。
- **`partitioner.rs`**：路径成分白名单（拒绝空/`.`/`..`/`/`/`\`/`=`/控制字符），杜绝路径注入；`QueryFilter` 时间窗与分区小时交集剪枝正确（端点测试覆盖）；hive 路径往返解析严格校验键序。
- **`writer.rs`**：`(table, partition)` 分组缓冲、阈值自动 flush、临时文件 + rename 原子写、失败组保留缓冲可重试；`open()` 去重索引恢复策略（raw 优先、标准表兜底、跳过 levels 表）合理。
- **`reader.rs`**：分区剪枝 + 行级 ms 粒度半开窗过滤；raw 层按解码后 envelope 的有效时戳过滤；schema evolution 投影（缺失可空列填 NULL、未来版本拒绝、legacy 无元数据按 v1）实现与 DESIGN §3.6 完全一致。
- **`duckdb.rs`**：薄封装，glob 校验 layer 归属，无 SQL 注入面（调用方拼参数化查询）。
- **`quant-events` 新增 OI/Liquidation/InstrumentMetadata**：校验完整（非负、正数、非空字符串），serde 往返测试覆盖；`MarketEvent` 的 `symbol()`/`timestamps()`/`validate()` 三处 match 全部补齐。
- **`market-gateway` IPC 接入**：只在本地队列 consumer 端发布、非阻塞；丢事件绝不静默（Dropped 计数 + warn，序列号照常消耗可观测 gap）；`Closed` 置位不中断本地排空；无 IPC 参数时 summary 与 P3 前完全一致（`ipc` 字段 `skip_serializing_if`，回归测试锁定）。10 个 ipc_integration 测试覆盖 ring/uds/shm 双进程、参数校验、ready-file 超时、drop 计数。
- **`storage-sink`**：SHM 无对端关闭信号强制 `--events`/`--done-file`（校验 + 测试）；done-file 需 100ms 空闲去抖 + 二次 try_recv 确认，避免误停；`stop_reason` 五态枚举完整。
- **范围边界**：`git diff 9481853..217f4f1` 确认 `quant-ipc`/`quant-orderbook`/`quant-gateway`/`quant-binance`/`quant-hyperliquid` **零改动**，P4 未触碰前序阶段代码。

## 5. 文档一致性核查

| 文档 | 结论 |
| --- | --- |
| `docs/p4/DESIGN.md` | 与实现一致，含限制披露（raw 层非原始帧、去重索引全量扫描、单写者、MSRV 未实测）。唯一不符：§4 “报告仍尽力输出” vs P4-M02。 |
| `docs/p4/BENCH.md` | 5 项 Criterion 复现一致（差异 ≤ 3%，口径披露了 run-to-run 波动与 20 样本限制）；端到端数字与 e2e 断言一致；无 P2 时期“9 项/8 项”类计数错误。 |
| `docs/p4/TODO.md` | A/B/C 分类诚实：CI 接入缺口（P4-TODO-03）、MSRV（-04）、soak（-05）、compaction（-06）、多写者（-11）、Linux（-12）、与 Python 布局分叉（-14）均属实。**缺口**：未提及 iceoryx2 1.89 才是 MSRV 真下限（见 P4-M01）。 |
| `docs/RUST_MIGRATION_PLAN.md` §9.4 / §88 | 与实测一致；`rust-version` 调整记录归因不完整（同 P4-M01）。 |
| `rust/README.md` | P4 段落准确（13 表、分区、去重、evolution、DuckDB），无陈旧描述。 |
| `fixtures/p4/` | 13 条样例覆盖全部事件类型与跨日/跨 venue 分区；`parquet_sample/` 19 文件经 Python DuckDB 独立核验（见 §2）。 |

## 6. CI 与基线

- `.github/workflows/ci.yml` 仍无 `quant-storage`/`storage-sink`/DuckDB 相关步骤（P4-TODO-03 已如实登记，属已知缺口而非隐瞒）；现有 job 的 `maturin develop` + pytest 路径已覆盖新互操作测试，`cargo test --workspace` 会自动包含 quant-storage 测试，故推送后 CI 大概率通过——但 `duckdb` 首次构建需网络下载预编译库（runner 上未验证，P4-TODO-03 的风险点）。
- Python 基线：pytest **638 passed**（基线上移 7 个）、mypy **883/94 无回退**；P2 时期的 mypy 回退已在 `ed3fd55` 修复，本阶段无新增 Python 门禁债。

## 7. 提交前清单与建议

1. **可推送**：`217f4f1` 无阻断项，待你确认后执行 push（P4-TODO-01），推送后观察远端 CI（重点：duckdb 下载预编译库是否成功）。
2. **建议随下批提交修复**：P4-M01（`rust-version` → `1.89` 并修订 P4-TODO-04 归因）、P4-M02（flush 失败仍输出 summary）。
3. **可延后**：P4-M03、P4-I01/I02/I03；compaction/多写者/原始帧旁路已由 TODO 诚实登记，属 P5+ 范围。
4. **P5 前提示**：P4-TODO-14（Rust 与 Python Parquet 目录布局分叉）需在 P5 特征表设计前定统一方案，否则特征层会同时面对两套路径约定。

## 8. 结论

P4 交付真实、测试充分、文档与实测一致、限制披露诚实，未发现 P2 时期“假绿”“文档漂移”级别的问题。**建议：确认后推送 P3+P4 两个提交；`rust-version` 声明修正（P4-M01）作为下一批提交的第一项。**
