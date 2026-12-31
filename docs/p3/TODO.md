# P3 开放式 TODO（需用户确认或被环境阻塞的事项）

> 本文件记录 P3「共享内存 IPC」阶段**未自动执行**的事项：需要用户逐项确认、或受当前环境/阶段范围限制而无法在本轮闭环的内容，均在此登记，避免被静默忽略。
> 已完成内容与实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.3、`docs/p3/DESIGN.md`、`docs/p3/BENCH.md`。

## A. 需要用户确认后才能执行（本轮按要求跳过）

| ID | 事项 | 当前状态 | 需要用户确认什么 |
| --- | --- | --- | --- |
| P3-TODO-01 | 将 P3 提交推送到远端分支 `feature/rust-quant-engine` | 本地提交到 `feature/rust-quant-engine`（见 `git log`），**未 push**；`main` 保持不动 | 是否允许推送开发分支；是否需要同时开 PR |
| P3-TODO-02 | 是否把 P3 合并进 `main` 或打 tag | 未执行任何合并/打标 | 合并时机与目标分支策略（P2 合并同样待确认，见 `docs/p2/TODO.md` P2-TODO-02） |
| P3-TODO-03 | GitHub Actions 远端实跑（`rust-arm64` on `macos-14`） | 仅本机 macOS 26.5.2 ARM64 验证；未触发远端 CI。P3 新增 `shm`/`uds` 双进程测试依赖 `iceoryx2` 在 GitHub runner 上的命名共享内存/信号量行为，尚未验证 | 是否推送后观察远端 CI；若 runner 上 `iceoryx2` 受限，是否允许 CI 中把 shm 测试标记为环境相关（或改用 Linux runner 验证） |
| P3-TODO-04 | `Cargo.toml` MSRV 声明与真实最低版本对齐 | workspace 仍声明 `rust-version = "1.85"`（承 P2-TODO-04），未在 1.85 实测；新增 `iceoryx2 0.11`/`rmp-serde`/`rtrb 0.4`/`memory-stats 1.2` 可能要求更高 Rust 版本 | 是补 MSRV CI job 并在必要时提高 `rust-version`，还是仅按实测 `rustc 1.101.0` 声明 |
| P3-TODO-05 | 长时间（> 24h）IPC 稳定性/内存泄漏 soak | 仅做秒级基准（20k–100k 事件）与功能测试；未做长时持续收发、反复建连/断连与 RSS 增长观测 | 是否允许/需要在本机跑长时 soak 及其预算 |
| P3-TODO-06 | `market-gateway` 接入 IPC 输出（网关→策略端到端链路） | P3 交付 IPC crate + 基准 + 双进程测试；`market-gateway` 仍通过自身有界队列输出计数，尚未把事件发布到 `quant-ipc`，也无策略消费端 | 是否在 P4 之前就接入网关→IPC→策略（涉及对 `market-gateway` 输出接口的改动），或按原计划随 P7/P9 策略/OMS 一起接入 |

## B. 环境限制 / 阶段范围导致未完成

| ID | 事项 | 原因 / 证据 | 后续动作 |
| --- | --- | --- | --- |
| P3-TODO-07 | iceoryx2 崩溃恢复（`kill -9` 后陈旧服务/共享内存段清理）验证 | 未做 `kill -9` 专项长测；已知崩溃后 `/tmp`（macOS）可能残留 iceoryx2 段，服务创建可能失败（`ipc-bench/README.md` 已注明人工清理），crate 未实现自动清理 | 增加崩溃恢复集成测试（子进程 `abort`/`kill` 后重建服务）并评估清理策略；失败时返回 `IpcError::Config/Backend` 已有路径 |
| P3-TODO-08 | 跨平台验证（Linux x86_64 / Windows） | 仅在 macOS 26.5.2 ARM64 实跑；UDS 路径长度（macOS ≈104 B）、iceoryx2 Linux 路径、Criterion 数值均未在 Linux 验证 | 在 Linux runner 上跑 `cargo test --workspace`（尤其 `quant-ipc` 集成测试）并补跨平台基准 |
| P3-TODO-09 | SHM 对端关闭检测、尾部丢弃可见性 | 设计限制（见 `docs/p3/DESIGN.md` §4.2/§5）：shm 队列空时 `recv_timeout` 只能超时返回 `Ok(None)`，不伪造 `Closed`；尾部丢弃只能由生产端 `dropped` 看到，消费端无后续帧可报 | 若后续需要可靠 EOF/尾部确认，可增加显式控制帧/心跳或 `flush + 哨兵帧` 语义；当前以生产者 `dropped` 指标与守护进程超时兜底 |
| P3-TODO-10 | UDS 单连接、无重连；陈旧 socket 不自动清理 | v1 设计为单 publisher/单 subscriber；`bind` 遇已存在路径直接 `Config` 错误（不 probe、不删文件）；EOF 异步，`flush()` 后才保证排空 | 若策略/网关需要断线重连或一发布多订阅，评估多连接/重连状态机与 stale socket 策略（P7/P9 前） |
| P3-TODO-11 | `quant-ipc` 异步（tokio）适配 | 当前为同步阻塞 API（`recv_timeout`/`try_recv`），未提供 `AsyncRead/AsyncWrite` 或 tokio channel 桥接；`market-gateway` 使用 tokio | 若 P4/P7 消费端需要异步，新增 feature flag + 桥接层（不改变现有同步语义） |
| P3-TODO-12 | SignalGate 跨所/跨 symbol 联动抑制 | 当前 `SignalGate` 支持全局与单 symbol 粒度；多所同一资产（如 Binance 断连是否抑制 Hyperliquid 同名 symbol）未定义，属于 P7 策略语义 | P7 定义资产映射与联动规则后在策略层或扩展 `SignalGate` 实现 |

## C. 性能优化候选（非 P3 门禁）

| ID | 事项 | 当前实测 | 后续动作 |
| --- | --- | --- | --- |
| P3-TODO-13 | 大快照（1000 档/侧）编解码吞吐 | encode 177.64 µs / decode 105.49 µs，shm 端到端 ≈5.2k 帧/s（≈300 MB/s）；每帧均调用 `EventEnvelope::validate()` | 若 P4/P5 全量快照吞吐成为瓶颈，评估更紧凑编码（列式/定点）或收窄校验路径，并用 `docs/p3/BENCH.md` 回归对比 |
| P3-TODO-14 | UDS 高突发排队延迟 | 批处理模式下 20k trade 延迟 p50 13.4 ms、p99 24.9 ms（channel+线程批处理导致），并非逐帧延迟 | 若 UDS 需用于低延迟场景，评估 `SO_NOSIGPIPE`/直接 write、减少中间 channel 拷贝或改用 shm；当前 UDS 定位为 fallback |
| P3-TODO-15 | `quant-ipc` 指标在双进程下不聚合 | ring 两端共享 `MetricsHandle`；shm/uds 两端各自计数（`DESIGN.md` §7）；`ipc-bench` 在报告中汇总，但库本身未提供跨进程查询接口 | 如需集中监控，P9/metrics crate 接入时聚合或提供查询服务 |

## D. 前序阶段遗留（仍然有效）

| ID | 事项 | 说明 |
| --- | --- | --- |
| P2-TODO-12 | Hyperliquid coin 规范化 | 仍有效；`quant-hyperliquid` 只校验字符形状，不自动转大写 |
| P2-TODO-13 | 多 symbol 快照串行与重连耗尽退出码 | 仍有效；与 P3 IPC 无直接关联，待策略/网关集成时一并决定 |
| P2-TODO-14 | `quant-gateway` 缺 Criterion bench / 独立 tests / tracing 调用等 | 仍有效；P3 未修改 `quant-gateway` |
| P2-TODO-05 | 真实公开行情长时在线 soak（>24h） | 仍有效；P3 仅本机离线 IPC 基准 |
| P2-TODO-01/02/03/04 | P2 推送、合并、远端 CI、MSRV | 与 P3-TODO-01~04 是同一批待确认事项，确认后可合并处理 |

## E. 验证方式

- 每次改动 `quant-ipc` 或 `ipc-bench` 后检查本文件是否需要更新；P3 收口时 A 类条目须经用户确认后再执行。
- 本文件不作为跳过测试的借口：P3 的双进程往返（ring/shm/uds）、丢事件/gap 可观测、配置校验、坏帧处理、SignalGate 状态机单测与集成测试均已真实运行并通过（`cargo test --workspace` 211 passed, 0 failed；见 `docs/RUST_MIGRATION_PLAN.md` §9.3）。
