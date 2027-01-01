# P3 代码评审报告 — Rust 共享内存 IPC 传输层（quant-ipc / ipc-bench）

> 评审对象：本地提交 `9481853`（`feat: add Rust shared-memory IPC transports, signal gate and benchmarks (P3)`，未推送；远端 `origin/feature/rust-quant-engine` 仍在 `a2d2065`）。
> 评审方式：只读独立评审 + 全量门禁/基准复跑；评审人不修改任何实现源码、不执行 git 写操作。
> 评审时间：2026-12-31 22:35–22:40（本机 macOS 26.5.2 ARM64 / Apple M1 Pro / rustc 1.101.0）。
> 说明：评审期间另一个并行会话在工作区开始 P4（出现未跟踪的 `rust/crates/quant-storage/`、`rust/apps/storage-sink/` 及 `rust/Cargo.toml`/`Cargo.lock`/`quant-events` 的未提交修改）。本文全部结论仅针对提交 `9481853` 的 P3 代码；门禁复跑发生在 P4 文件落盘之前，测试计数与 P3 提交内容一一对应。

## 总体结论

**P3 质量为三个阶段中最高，未发现阻断项；具备推送条件（推送动作本身仍待用户确认，见 P3-TODO-01）。**

- 全部核心门禁在本机实测通过：`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（**211 passed, 0 failed**）、`cargo audit`（0 漏洞）、Criterion bench 8 项实跑、`ipc-bench` 6 组场景实跑（含双进程 shm/uds 与满缓冲丢弃）、`pytest` **631 passed**、`mypy .` **883 errors / 94 files**（与 P0/P1 基线持平，P2 时期的 +10 回退已被 `ed3fd55` 修复）。
- 「不得静默丢事件」的核心验收经实测成立：容量 16 + 消费者延迟 50µs 场景下 `dropped=1957`，消费端观测 `missing_events=1904`、`transport_gaps=26`，且 `missing_events ≤ dropped` 不变式在双进程测试中被持续断言。
- 遗留问题均为中低优先级（1 项已证实的 MSRV 声明错误、1 项序列跟踪器边界缺陷、若干交付物/文档项），不阻塞推送，建议在进入 P4 评审前择机修复。

## 1. 门禁实测矩阵（复跑于提交 `9481853`）

| 门禁 | 结果 | 与迁移计划 §9.3 声称对比 |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 通过（exit 0） | 一致 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过，0 警告（exit 0） | 一致 |
| `cargo test --workspace --no-fail-fast` | **211 passed, 0 failed**（P2 166 + quant-ipc 单测 27 + shm/uds 集成 13 + two_process 5） | 一致 |
| `cargo audit --file rust/Cargo.lock` | 0 漏洞；1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，exit 0） | 一致 |
| `cargo bench -p quant-ipc --bench ipc_bench` | **8 项**全部实跑（见 §4） | 声称「9 项」，实为 8 项（见 P3-M03） |
| `ipc-bench` 6 组场景（ring/shm/uds trade、shm snap20/snap1000、shm 满缓冲丢弃） | 全部 exit 0，`publish_errors=0`、`decode_errors=0`、`transport_errors=0`；丢帧场景 `missing_events ≤ dropped` 成立 | 数值在文档声明的 ±10–30% 波动带内 |
| `pytest tests/ -q -m "not live"` | **631 passed, 8 deselected** | 一致（P3 未改 Python） |
| `mypy .` | **883 errors / 94 files** | 一致（P2 评审发现的 893/95 回退已由 `ed3fd55` 修复，恢复基线） |

Criterion 复跑关键数值（20 样本，与 BENCH.md 对比均在噪声内）：ring 往返 277.9 µs/1024 帧（3.68 Melem/s，声称 3.56）；`encode/decode_trade` 666/619 ns（声称 602/631）；20 档快照 4.36/2.78 µs（声称 4.27/2.74）；1000 档快照 180.2/104.3 µs（声称 178/105）；SignalGate Gap→Snapshot 64 次周期 31.96 µs（声称 30.96）。

## 2. 逐模块审查结论（只读审查，未发现问题的高风险面）

- **wire frame（`frame.rs`）**：28B 小端 header 编解码完整校验 magic/version/kind/flags/seq≠0/payload_len≤max_frame_bytes；`decode_frame` 校验 payload 长度一致性；`encode_envelope`/`decode_envelope` 两端均过 `EventEnvelope::validate()`；校验/编码失败发生在序列号分配之前。UDS reader 对 `payload_len` 有上限约束，无内存放大风险。
- **Ring（`ring.rs`）**：`rtrb` SPSC 按值移动；满则显式 `Dropped(QueueFull)` 并消耗序列号；`is_abandoned` 后正确返回 `Closed`；端点只能领取一次。
- **SHM（`shm.rs`）**：`ipc_threadsafe::Service`（满足 `Send`，跨进程协议一致）选择合理；服务属性指纹（transport/capacity/max_frame_bytes）在 open 时校验，配置不匹配映射为 `Config` 错误；`DiscardData` 下 `Ok(0 receivers)`/`UnableToDeliver`/loan 失败统一计为 drop，无静默丢失路径；`LoanError::ExceedsMaxLoanSize` 正确判为配置错误而非运行时丢帧；坏帧 `decode_errors` 计数后继续排空。
- **UDS（`uds.rs`）**：端到端有界背压链路（consumer channel 满 → reader 阻塞 → socket 反压 → writer 阻塞 → producer channel 满 → 显式丢弃）实现正确；`flush()` 语义明确（丢弃 sender → writer 排空已接受帧 → 关 socket）；`bind` 拒绝已存在路径且 drop 时 unlink；EOF 异步在文档与模块注释中如实披露；framing 不可信时直接断连而非带病解析。
- **SignalGate（`gate.rs`）**：状态机与 `L2OrderBook::is_usable()` 语义一致；重复 Gap 不重复 transition；快照只清 `BookGap`、TransportGap 必须显式 `resume_after_resync()`（fail-safe 方向正确）；7 项单测覆盖文档状态表全部行。
- **`ipc-bench` 编排（`main.rs`）**：ready-file 保证「订阅端先于发布端」；consumer 的 done-file/`Closed`/超时三层停止规则与各 backend 的 EOF 能力精确对齐；stdout 单行 JSON 由集成测试强制断言。
- **公开行情边界**：`quant-ipc` 与 `ipc-bench` 无任何环境变量读取（grep 验证）、无网络 socket（UDS 仅本地 AF_UNIX）、无凭证/签名/下单代码；workspace `#![forbid(unsafe_code)]` 覆盖全部新代码，跨进程共享内存全部经 iceoryx2 安全 API。

## 3. 问题清单（按优先级）

### P3-M01（中高 / 声明正确性）MSRV 声明 `1.85` 已被证实为假，`iceoryx2 0.11` 硬性要求 `1.89`

- 证据：`~/.cargo/registry/src/*/iceoryx2-0.11.0/Cargo.toml:14` 声明 `rust-version = "1.89"`；workspace `rust/Cargo.toml` 仍声明 `rust-version = "1.85"`。cargo 会校验依赖图内的 `rust-version`，任何 1.85–1.88 工具链将直接拒绝构建整个 workspace（报 "package `iceoryx2 v0.11.0` cannot be built because it requires rustc 1.89 or newer"）。
- 影响：本机（1.101）与 CI（`dtolnay/rust-toolchain@stable`）不受影响，故不会红 CI；但 MSRV 声明对下游使用者的承诺失效。P3-TODO-04 的表述（"可能要求更高版本"）低估了确定性——这不是"待确认"而是已证实的声明错误。
- 建议：将 workspace `rust-version` 提升为 `1.89`（连带修正 `DESIGN.md` §8），或在必要评估后降级 iceoryx2 大版本（不推荐，API 面变化大）。

### P3-M02（中 / 边界正确性）`SequenceTracker` 收到重复/乱序帧后回退基线，可对后续合法帧误报缺口

- 位置：`rust/crates/quant-ipc/src/transport.rs:166-183`。`observe` 在 `seq <= last` 分支只记录 `errors`，但随后无条件执行 `self.last_seq = Some(seq)`，把基线**回退**到较小的 seq。之后到达的正常帧（如原 `last+1`）会被算出 `missing_before = seq' - seq - 1 > 0`，经 `SignalGate` 放大为**全局** `TransportGap` 抑制（误伤全部 symbol，且需要人工 `resume_after_resync()` 才能恢复）。
- 与代码注释矛盾：同函数注释写 "Duplicate or out-of-order frame: record an error but **do not fabricate a gap count**"，而回退基线恰恰会在下一帧制造虚假 gap 计数。
- 现实触发面：v1 三种 backend 均为单发布者 FIFO，正常路径不会出现乱序；潜在触发包括未来多路复用/重放/多发布者扩展。属于「契约与实现不一致 + 埋雷」而非当前可复现故障。
- 建议：`seq <= last` 时不更新 `last_seq`（保留原基线）；补一条「重复帧后接续帧仍 missing=0」的单测。

### P3-M03（低 / 文档准确性）Criterion 基准项数多处写「9 项」，实际为 8 项

- `docs/p3/BENCH.md:41`、`BENCH.md:121`、`docs/RUST_MIGRATION_PLAN.md:200`、`:208` 均写 "9 项 Criterion"；`benches/ipc_bench.rs` 实际注册 `1（ring_roundtrip）+ 6（codec）+ 1（signal_gate）= 8` 项，且 BENCH.md §4 的表格本身就只有 8 行。复跑亦确认 8 项。
- 建议：四处统一改为 8 项。

### P3-M04（中低 / 交付物完备性）`quant-ipc` 无 `tracing` 依赖与任何日志调用，未登记 TODO

- 迁移计划 §1 要求每个新 crate 具备"结构化日志"；`quant-ipc` 全 crate 0 处日志（与 P2 的 `quant-gateway` 同款缺口，后者已登记 `P2-TODO-14(e)`，但 P3 未把自身缺口登记进 `docs/p3/TODO.md`）。`DESIGN.md` §6 推荐消费循环里 `tracing::warn!(?t, "signal gate transition")`，消费者（P7/P9）会需要，库自身至少应在 drop/Closed/decode_error/Backend 错误路径提供日志或至少登记该缺口。
- 建议：补 `tracing` 依赖与关键路径 `warn!/error!`（或明确在 TODO 中登记决策），并同步登记进 `docs/p3/TODO.md`。

### P3-M05（低 / 语义可区分性）SHM「无订阅者」与「队列满」合并计为 `QueueFull`

- `shm.rs:370-377`：`Ok(0 receivers)` 既覆盖 subscriber 缓冲满，也覆盖"尚无订阅者"。两者都正确地计为 drop（无静默丢失），但统一归入 `DropReason::QueueFull` 使下游无法区分「订阅端没起来」（部署错误信号）与「订阅端消费不过来」（容量信号）。DESIGN.md §4.2 描述了行为但未讨论区分。
- 建议：后续为 `DropReason` 增加 `NoSubscriber` 变体（或在指标中分列），非阻塞项。

### P3-M06（低 / 边界窗口）UDS writer 写失败后已 `Delivered` 计数的帧可能丢失且生产端计数不减

- `uds.rs:403-412`：writer 线程 `write_all` 失败即 break 关闭，channel 中剩余已接受帧不再写出；这些帧在生产端已计入 `published`（`Delivered`）但永不抵达，消费端只看到 gap 或 `Closed`。socket 故障的极端路径，生产端 `errors` 计数可见，损失可经序列号观测，无静默丢失——仅计数语义上 `published` 不等于"已写出"。
- 建议：如需精确对账，writer 失败时可将未写出帧数计入独立计数（非阻塞项）。

### 信息项（无需修复）

- `frame.rs:116` 的 `u32::try_from(payload_len).unwrap_or(u32::MAX)` 是死防御（usize 由 u32 转来，64 位平台恒成功），无行为影响。
- ring `recv_timeout` 50µs / shm 100µs 轮询：空闲 CPU 开销低但非零；若 P7 消费端对唤醒延迟敏感，可评估 eventfd/信号量唤醒（shm 场景受 iceoryx2 API 限制）。
- `ipc-bench` ring 吞吐本次复跑 1.96M ev/s vs BENCH.md 2.70M（-27%，在文档声明的 ±10–30% 波动带内）；做回归对比时应以 Criterion 数值为准（文档 §6 已有此建议，成立）。
- 双进程 shm/uds 测试依赖 iceoryx2 在 GitHub runner 上的命名共享内存/信号量行为，尚未在远端验证（P3-TODO-03 已如实登记；CI 会真实执行这些测试，若 runner 受限会红 CI，推送后需观察）。
- 全 lock 传递依赖中的高 MSRV 包（P2 遗留：`icu_* 2.4.0` 要求 1.88）仍存在，与 P3-M01 一并处理。

## 4. 文档一致性核查

`docs/p3/DESIGN.md`、`BENCH.md`、`TODO.md` 整体质量高、口径诚实（UDS 13–25ms 批处理排队延迟的解释、RSS 口径、单次样本声明、"基准数值不代表跨平台承诺"等均如实），`DESIGN.md` 与实现逐条对照未发现行为级矛盾（`SequenceTracker` 注释与实现的矛盾见 P3-M02）。需修正的仅：

| 位置 | 问题 |
| --- | --- |
| `docs/p3/BENCH.md:41,121`、`docs/RUST_MIGRATION_PLAN.md:200,208` | "9 项 Criterion" → 实为 8 项（P3-M03） |
| `docs/p3/TODO.md` P3-TODO-04 | 应从"可能要求更高"改为"已证实 `iceoryx2 0.11` 要求 1.89"（P3-M01） |
| `docs/p3/TODO.md` | 缺少 `quant-ipc` 无 tracing 日志的交付物缺口登记（P3-M04） |

## 5. P2 评审闭环复核

- `ed3fd55`（fix(p2)）已落地并实测确认：PyO3 parity（`maturin develop` 后 pytest 631 passed，P2-B01 关闭）、mypy 基线恢复 883/94（P2-M07 关闭）、脚本 ruff/mypy 修复。迁移计划 §9.2 对 P2 评审项的关闭记录与代码现状一致。
- P2 的 H04/M02–M06 按 P2 评审口径仍开放，登记在 `docs/p2/TODO.md`，与 P3 无耦合。

## 6. 提交与推送前清单（建议）

1. **可先推送**：P3 提交 `9481853` 无阻断项；推送后观察远端 `rust-arm64` job（重点：iceoryx2 双进程测试在 GitHub runner 上是否通过，P3-TODO-03）。
2. **建议随下批提交一并修复**：P3-M01（rust-version → 1.89）、P3-M02（SequenceTracker 基线不回退 + 单测）、P3-M03（8 项计数）。
3. **择机处理**：P3-M04（tracing 缺口登记/补齐）、P3-M05/M06。
4. **注意工作区状态**：当前工作区已有并行会话的 P4 未提交改动（`quant-storage`、`storage-sink`、`Cargo.toml`/`Cargo.lock`/`quant-events`）；提交 P3 相关修复时注意与 P4 变更分离。
