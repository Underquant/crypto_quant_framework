# P2 代码评审报告 — Rust 公开行情网关（Binance USD-M / Hyperliquid）

| 项目 | 内容 |
| --- | --- |
| 评审日期 | 2026-12-31 |
| 当前分支与 Git 状态 | 分支 `feature/rust-quant-engine`；HEAD = **`bf565dd`**（本地提交 `feat: add Rust public market-data gateway ... (P2)`，提交时间 21:43:23），**尚未 push**：`origin/feature/rust-quant-engine` 仍为 `a2d2065`，`main` 保持 `4363b3e` |
| 工作区未提交改动 | **P2-B01 的修复补丁**（`rust/crates/quant-orderbook/src/lib.rs` 与 `rust/crates/quant-py/src/lib.rs` 共 2 个文件，新增 `SequencePolicy::BinanceLegacy`）**尚未 commit**；另有本评审文档 `docs/P2_REVIEW.md`（untracked）及 pytest 临时目录 `.pytest_tmp/` |
| 评审与复测窗口 | 初查 21:05–21:31（另一并行会话实时写码）；最终门禁复测于 **21:45** 在最新状态下完成（分别测试了 `bf565dd` 单独提交态与叠加工作区 `BinanceLegacy` 补丁后的状态） |
| 本机工具链 | macOS ARM64，`rustc 1.101.0`（workspace 声明 `rust-version = "1.85"`），Python 3.12（uv），maturin 重编 PyO3 |
| 评审边界 | **本人仅做只读审查、跑门禁与写本文档**：未修改任何 P2 实现源码、未执行 `git add` / `commit` / `push` / 合并 `main`（本地提交 `bf565dd` 与工作区的 `BinanceLegacy` 补丁均由并行会话产生） |

> **并发会话说明**：评审期间另一会话持续实现并修复 P2，并在 21:43:23 完成了本地提交 `bf565dd`；随后又发现 PyO3 跨语言一致性回退（与本文 P2-B01 相同），于 21:44 左右在工作区写入 `BinanceLegacy` 补丁但**尚未提交**。为避免误判，下文同时列出「提交 `bf565dd` 单独状态」和「当前工作区叠加补丁后状态」的实测结果，并区分「终态仍存在」「已在工作区修复但未入库」「评审中已修复并验证」三类结论。

---

## 总体结论

**当前不建议直接推送现有本地提交 `bf565dd`；先把工作区的 P2-B01 修复补丁一并提交，并优先闭环高优先级项 H01–H03 后再推送开发分支。**

核心理由如下：

1. **`bf565dd` 单独推送必红 CI（PyO3 跨语言 parity 失败），修复补丁目前还没进 commit**：
   - 用 CI 相同流程在 `bf565dd` 上执行 `maturin develop` 重编扩展后跑 pytest，实测 **1 failed, 630 passed**（`test_orderbook_snapshot_delta_gap_and_recovery_parity`）。直接在不重编的情况下跑 `pytest` 得到的 631 passed 是加载了 P1 旧扩展的“假绿”。CI 的 `python` 与 `rust-arm64` 两个 job 都先执行 `maturin develop` 再跑 pytest，因此只推 `bf565dd` 必然失败。
   - **并行会话随后在工作区写入的修复（`SequencePolicy::BinanceLegacy`）经验证有效**：本人在叠加该补丁的工作区重新执行 `maturin develop` + `pytest tests/ -q -m "not live"` → **631 passed**；`cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace`（**165 passed / 0 failed**）也全部通过。
   - 结论：修复已存在但**未 commit**。推送前务必把这 2 个文件一并提交（不要只推 `bf565dd`）。
2. **迁移计划第 128 行的专项停线条款已不再触发**：初查时 Binance USD-M 误用 Spot 的 `U > prev_u + 1` 判缺口导致真实数据第一帧后误报 Gap；21:30:49 起按 `pu` 链修正后，终态真实 fixture 回放 **130 条 delta、0 gap**，单测与 bench 全部通过。
3. **但仍有 4 项高优先级运行期/契约缺陷未修复**：HL `error` 频道不重订阅且订阅未确认即上报 `Connected`（H01）、离线回放 `monotonic_ns` 放大 1e6 且队列满丢 delta 不作废本地簿（H02）、Binance 丢弃 `Degraded → Connected` 恢复事件导致下游信号永久抑制（H03）、REST 快照串行内联阻塞 WS 读循环（H04，已在 `TODO.md` P2-TODO-13 披露但未修）。此外 `max_message_bytes` 虽补了应用层检查，但 Binance 超限时对 depth delta 静默丢弃而不重同步（H05）。
4. **基线、交付物与文档仍有欠账**：新录制脚本有 11 个 ruff 错误与 10 个 strict mypy 错误，导致全库 `mypy .` 从 P1 的 883 errors/94 files 回退到 **893 errors/95 files**；`quant-gateway` 缺少迁移计划 §1 硬要求的结构化日志（`tracing`）、非空集成测试目录与 Criterion bench；MSRV 声明 1.85 低于 lock 中传递依赖的 1.88；`rust/README.md` 与 `fixtures/p2/README.md`、`TODO.md` 仍有少量过期或错误描述（而迁移计划 §9.2 与 `EXCHANGE_API_VERIFICATION.md` 已在 `bf565dd` 中补齐/更新）。

---

## 1. 当前仍存在的阻断与代码问题（基于最新状态复核）

### 1.0 阻断状态专项（P2-B01）：PyO3 parity 修复已验证有效，但尚未 commit 到本地提交中

- **根因与现象**：P2 将 `SequenceValidator::new()`（`quant-orderbook/src/lib.rs:68-74`）和 `L2OrderBook::new` 默认策略改为 `SequencePolicy::BinanceUsdm`，其 `pu` 不匹配分支报 `expected_sequence = last, received_sequence = pu`（`lib.rs:160-167`）。而 `quant-py` 的 `PySequenceValidator` 与 `PyL2OrderBook` 未指定策略，Python 端行为被静默改变。
  - 在 `bf565dd` 提交态实测：快照 `L=100`、先应用 `(101,101,100)` 后收到 `(105,105,104)`，P1 parity 测试（`tests/test_rust_core_parity.py:898`）期望 `(102, 105, 3)`，实际返回 `(101, 104, 3)`，`maturin develop` 后全量 pytest 为 **1 failed / 630 passed**。
- **工作区已落地的修复（尚未 commit）**：
  - `quant-orderbook/src/lib.rs:52` 新增 `SequencePolicy::BinanceLegacy`，`:211-230` 严格恢复 P1 的判定顺序（先 `U > last+1` 报 `(last+1, U)`，再 `pu != 0 && pu != last` 报 `(last, pu)`，不做重叠拒绝）。
  - `quant-py/src/lib.rs:1818` 改为 `SequenceValidator::with_policy(SequencePolicy::BinanceLegacy)`，`:1862` 改为 `L2OrderBook::with_policy(symbol.inner, SequencePolicy::BinanceLegacy)`。Binance Rust 网关继续使用 `DepthSynchronizer` 中显式指定的 `SequencePolicy::BinanceUsdm`（`sync.rs:88,283`），互不干扰。
- **本人独立复测结果（叠加工作区补丁后）**：
  - `uv run --no-sync maturin develop --manifest-path rust/crates/quant-py/Cargo.toml` → 退出码 0；
  - `uv run --no-sync pytest tests/ -q -m "not live"` → **631 passed, 8 deselected**（恢复 P1 基线）；
  - `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` → 均退出码 0；`cargo test --workspace` → **165 passed / 0 failed**。
- **剩余行动（必须做）**：将上述 2 个 `.rs` 文件与工作区一并 `commit`（或 amend/追加修复提交），确认推送的 commit 树中已包含 `BinanceLegacy`；否则远端 CI 依然失败。另外 `quant-py` 未向 Python 暴露 `SequencePolicy` 枚举参数，若未来希望 Python 用户显式选择 USDM 策略，可再补可选 `policy` 参数并同步 `stubs/crypto_quant_core.pyi`（非本次必做项）。

---

### 1.2 高优先级问题（High，当前工作区实测仍存在）

#### P2-H01（高 / 订阅可靠性，违官方核查建议 R10/R13）HL `error` 频道不重订阅、不断连，订阅未确认即报 `Connected`

- **位置**：`rust/crates/quant-hyperliquid/src/gateway.rs`
  - `:891-894`：收到 `Ok(HyperliquidWsMessage::Error(detail))` 只 `stats.errors += 1` 并 `warn!(..., "keeping the connection open")`。
  - `:691-695`：订阅帧发出后（未等 `subscriptionResponse`）即 `stats.connects += 1` 并 `publish_state(ConnectionState::Connected, None)`。
  - `:806-812`：`SubscriptionResponse` 只重置退避与打 info 日志，不维护已确认订阅集合。
  - 测试固化：`tests/gateway_ws.rs` 的 `error_frames_bad_payloads_and_unknown_channels_do_not_break_stream` 断言了“错误帧不影响流”的行为。
- **对照核查结论**：
  - `docs/p2/EXCHANGE_API_VERIFICATION.md` R10（`:200`）建议：任何 `channel=="error"` 视为订阅失败，记录 `data`、标记该订阅未就绪并按退避重发 `subscribe`。实现选择了相反策略，属于未在用户确认清单中明确批准的契约偏离。
  - R13（`:203`）建议含 `:` 的 HIP-3 coin 默认不订阅、需显式开启；`HyperliquidConfig::validate`（`:97-118`）允许 `coins` 直接包含合法形状的 `dex:coin` 并直接发订阅。
- **失效场景**：单个 symbol 订阅被拒（如 HIP-3 拼写或 `dex` 参数问题）后返回 `error`，其余频道的行情与 `pong` 持续刷新 `ConnectionMonitor.last_message_at`，网关整体一直保持 `Connected`；失败的订阅**既不再重发也不通知下游**，该 symbol 永久静默缺失。
- **修复建议**：按 `(channel, coin)` 跟踪订阅确认状态（收到 `subscriptionResponse` 才就绪）；`error` 时标记未就绪并按退避重发 `subscribe`（无法定位具体订阅时做连接级重连并向下游发布 `Degraded`），同步更新测试断言；HIP-3 `:` coin 增加显式启用开关或默认拒绝。

#### P2-H02（高 / 回放正确性）离线回放 `monotonic_ns` 放大 1e6，且队列满丢弃 delta 不失效本地簿

- **时间单位错误**：`quant-binance/src/gateway.rs:489` 中 `offset = recv_ns - baseline` 已经是纳秒差，却又执行 `u128::try_from(offset).unwrap_or(0) * 1_000_000`。回放约 15 秒的行情，`monotonic_ns` 跨度被放大到约 173 天，与 `receive_ts_ns` 差 6 个数量级（`benches/binance_bench.rs:83` 有同一笔误，另 `:45` 把毫秒值 `1.7e12` 传给 `from_epoch_ns`）。
- **队列丢弃不作废本地簿**：
  - `replay_fixture_dir` 的 `SyncEvent::Applied` 分支（`gateway.rs:535-543`）与 `deliver_replay_snapshot` 的 delta 循环（`:674-677`）调用 `replay_publish`（`:707` 起）；队列满/关闭时 `replay_publish` 只累加 `stats.queue_drops` 并返回 `false`。
  - 调用方仅跳过 `stats.deltas += 1`，不像在线路径（`:1293-1306`）那样执行 `mark_resync` + 请求快照，也不发 `GapEvent` 或中止回放。本地簿继续以 `Synced` 状态应用后续 delta，下游收到静默缺档的盘口。
  - `market-gateway/tests/cli_integration.rs` 中原先暴露丢事件的小队列测试已改为 `queue_capacity: 4096` 并断言 `dropped == 0`，没有覆盖小队列回放契约。
- **修复建议**：去掉 `monotonic_ns` 多余的 `* 1_000_000`（同步修 bench 两处时间戳换算）；回放时 `replay_publish` 返回 `false` 应立即返回错误终止回放（或对该簿标记失效并发 `GapEvent`），并补一条小队列下的明确契约测试。

#### P2-H03（高 / 断连恢复事件丢失）Binance 两个 Session 丢弃 `monitor.on_message` 返回值

- **位置**：`quant-binance/src/gateway.rs` `PublicSession::run` 的 `:1190, 1194, 1204, 1210` 与 `MarketSession::run` 的 `:1674, 1678, 1688, 1694`，共 8 处均写为裸调用 `self.monitor.on_message(now);`。
- **后果**：`ConnectionMonitor::on_message`（`quant-gateway/src/connection.rs:88-99`）在 `Degraded | Stale` 状态下收到消息会切回 `Connected` 并返回 `Some(Connected)`。Binance 心跳分支（`gateway.rs:1170`、`:1656` 起的 `ReadStep::Heartbeat`）只发布退化状态、从不发布恢复 `Connected`，`handle_text`（`:1222`、`:1706` 起）也不补发。一旦下游因 `Degraded` 暂停策略信号，后续行情恢复时**收不到 `Connected` 恢复事件**，信号会被持续压制直到整条连接超时重连。
- **对照**：HL `gateway.rs:739`、`:784` 正确使用了 `if let Some(recovered) = monitor.on_message(now)` 发布恢复状态。
- **修复建议**：Binance 两个 Session 改为与 HL 一致处理返回值并调用 `emit_connection_state`；补“静默 → Degraded → 正常帧 → 收到 Connected”集成测试。

#### P2-H04（高 / 读循环阻塞，已在 TODO 披露但未修）REST 快照串行内联阻塞 WS 读循环；重试耗尽退出码为 0

- **位置**：`gateway.rs:1169` `ReadStep::SnapshotDue => self.process_due_snapshots().await` 直接内联等待 `process_due_snapshots`（`:1382` 起）中的 `for index in 0..self.symbols.len()` 串行 `self.rest.depth(...).await`。
- **影响**：`select!` 分支执行期间不会并发轮询其它分支；多 symbol 同时重同步时，令牌桶等待 + HTTP RTT（实测 0.2–6s，单次超时上限 `read_timeout_ms` 默认 10s）会叠加阻塞 WS 读帧、Ping/Pong 回复与 `Heartbeat` 状态评估。
- **相关退出码问题（`TODO.md` P2-TODO-13(b) 披露）**：网关 `run()` 重连次数耗尽后返回 `Ok(stats)`，`market-gateway`（`src/main.rs:20-31`）仅对 `Err` 或 JSON 序列化失败 `exit(1)`，因此“异常耗尽重试预算退出”与“正常 shutdown”在进程退出码上无法区分（均为 0）。
- **现状说明**：`docs/p2/TODO.md` 新增 `P2-TODO-13` 如实记录了这两点并列为待用户确认事项，透明度值得肯定；但若 P3 要在其之上做 IPC 与策略信号联动，建议在 P3 前完成改造（快照拉取拆独立 task + channel 回传结果；重试耗尽返回非零退出码）。

#### P2-H05（中高 / 帧上限落地不完整且超限会静默破坏盘口）`max_message_bytes` 已加应用层文本检查，但未下沉 WS 配置且 Binance 超限不作废簿

- **21:42 已修复部分（予以肯定）**：Binance `handle_text`（`gateway.rs:1223-1230`、`:1707-1714`）与 HL `handle_inbound_text`（`:775-782`）已加入 `text.len() > self.config.gateway.max_message_bytes` 超限拒绝（此前配置完全未使用）。
- **仍存在的两个问题**：
  1. **未下沉到 tungstenite 传输层配置**：三处连接仍是裸 `connect_async`（Binance `gateway.rs:1019, 1543`；HL `gateway.rs:657`），未传 `WebSocketConfig`。tungstenite 0.30 默认 `max_message_size = 64 MiB`、`max_frame_size = 16 MiB`，应用层检查在完整消息组装进内存后才触发，配置的内存保护上限在传输层并不生效。
  2. **Binance 超限丢弃 depth delta 不做重同步（关键）**：`handle_text` 超限分支只做 `protocol_errors += 1`、`warn!` 后 `return`。如果超限帧是一条 `depthUpdate`，本地订单簿会**漏掉该条增量却继续保持 `Synced` 状态**，后续 delta 照常发布且无 `GapEvent`，造成静默盘口错位（HL 侧因 `l2Book` 是全量快照自愈，影响小得多）。
- **修复建议**：超限若发生在 Binance depth 连接上应直接断开重连或调用 `mark_resync` 并重拉快照（参考在线队列丢弃的处理）；同时用 `connect_async_with_config` 将 `max_message_bytes` 传入 tungstenite `WebSocketConfig`。

---

### 1.3 中优先级问题（Medium，当前仍存在）

#### P2-M01（中 / 限频退避偏离 R1）默认惩罚仍为 1s 固定值，`Retry-After` 解析异常可压成 1ms，符号加载限频不消耗退避预算

- **21:42 已补小项**：Binance `rest.rs:171` 已加 `.max(1)`，不再出现 0ms 惩罚。
- **仍存在**：
  - `DEFAULT_RETRY_AFTER_MS = 1_000`（`rest.rs:51`），无 `Retry-After` 头时固定惩罚 1s，缺少 R1（`EXCHANGE_API_VERIFICATION.md:191`）要求的“底 5s、上限 60s 指数退避 + jitter + IP 级请求熔断”。
  - `quant-gateway/src/rate_limit.rs:164-179` `parse_retry_after_ms`：对 `"inf"`、`"-5"` 这类非有限/负浮点字符串返回 `Some(0)` 而非 `None`；经 `.max(1)` 后变成 **1ms** 惩罚（本应视为无效头回落到默认惩罚）。
  - `gateway.rs:781-788` `load_symbol_index` 的 `RateLimited` 分支只 `sleep(retry_after_ms.max(1))` 重试，不调用 `backoff.next_delay()`（普通 `Err` 分支反而正常消耗退避预算）。

#### P2-M02（中 / 成交 ID 唯一性）HL `trade_id` 仅用裸 `tid`

- **位置**：`quant-hyperliquid/src/messages.rs:251` `trade_id: msg.tid.to_string()`（本次提交未改动）。
- **依据与范围**：官方说明 `tid` 是 50-bit hash，全局唯一成交标识应结合 `(block_time/coin, tid)`。当前 fixture 拆出的 196 笔成交 `distinct tid = 196` 未碰撞，属长期跨区块/跨品种去重误杀风险；Python 旧适配器也用裸 `tid`（双端若修正建议同步规划）。
- **修复建议**：改为 `format!("{}:{}:{}", msg.time_ms, msg.coin, msg.tid)`。

#### P2-M03（中 / 时间戳语义）HL 转换函数忽略传入的 `_ctx`，同帧多笔成交各自重采“处理时刻”作为 `receive_ts_ns`

- **位置**：`quant-hyperliquid/src/messages.rs:102` `pub struct MessageContext;`（空单元结构体）；`l2book_to_snapshot`、`:216 trade_to_tick`、`:264 active_asset_ctx_to_funding` 形参均为 `_ctx: &MessageContext` 但未使用，内部各自调 `MessageContext::capture(...)` / `capture_now()`（`:188, 244, 277`）。
- **后果**：同一 `trades` WS 帧里的多笔成交各自拿到不同的 `TimestampNs::now_utc()` 处理时刻充当 `receive_ts_ns`，而不是 socket 读帧时刻（对比 Binance `handle_text` 每帧只捕获一次 ctx）。参数名带下划线忽略也易误导调用者。
- **说明**：`activeAssetCtx` 无消息级时间戳，设 `exchange_ts_ns=None`、`is_settled=false`、`next_funding_time=None` 符合官方语义，无问题。
- **修复建议**：`MessageContext` 持有帧级本地时钟字段，在 `handle_inbound_text` 捕获一次后传入转换函数复用。

#### P2-M04（中 / 错误分类与默认限速）HL REST 非 2xx 全归 `Transport`、通用默认限速预算为 Binance 2400、R8 时间量级校验缺失

- `quant-hyperliquid/src/rest.rs:122-130` 将除 429/418 外的非 2xx（含 400/404）一律映射为 `GatewayError::Transport`，客户端 4xx 参数错误会被误作可重试传输错误（Binance `rest.rs` 区分了 5xx 与非 5xx）。
- `quant-gateway/src/config.rs:135` `GatewayConfig::default().rest_rate_limit` 默认是 `binance_usdm_default()`（2400/min）；虽然 `HyperliquidConfig::default()` 覆盖了 1200，`market-gateway` CLI（`TODO` / 迁移计划 §9.2 第 5 点）也保留了各所默认配置，但外部直接用 `HyperliquidConfig { gateway: GatewayConfig::default(), .. }` 构造会拿到 2 倍于 HL 官方 1200 weight/min/IP 的预算。建议在 `HyperliquidMarketData` 构造器内显式兜底校验或提供 `HyperliquidGatewayConfig::default()` 专用默认配置。
- 偏离 R8：`messages.rs:356` 对 `l2Book` 的 `time_ms` 未做 `>1e12` 毫秒量级校验/告警（若上游误传秒级时间会生成 1970 年事件时间）。

#### P2-M05（中 / Binance 解析健壮性与 R6）缺 `pu` 当作 0 回退 `U` 校验；`st` 与 250ms 档位未按核查建议处理

- `messages.rs:344` `prev_final_update_id: optional_u64(data, "pu", CTX)?.unwrap_or(0)` 混淆“缺 `pu` 字段”与“`pu=0`”；而 `quant-orderbook` 对 `prev_update_id == 0` 回退检查 `U == last+1`（`lib.rs:169-189`），在 USD-M `U` 正常跳跃的真实环境下会把协议字段缺失变成误报盘口 Gap。建议 USD-M 解析强制要求 `pu` 存在（缺失报 `Protocol` 错误）。
- R6 落地偏差：
  - `DepthUpdateEvent`（`messages.rs:84-103`）未解析/检查 `st`（`1`=UM、`2`=CM），R6 建议 `st != 1` 丢弃或告警；
  - `gateway.rs:73` `ALLOWED_DEPTH_SPEEDS` 含 `"250ms"`，R6 指出官方枚举仅 100ms/500ms，建议收窄。
- 小整洁项：`gateway.rs:18-20` 头注释仍说解析 `trade` 是因为 “recorded fixtures contain them”，而新 fixture 只有 `aggTrade`（`quant-binance/README.md` 表述已准确，代码注释未同步）。

#### P2-M06（中 / 交付物硬约束与 MSRV）`quant-gateway` 未满足迁移计划 §1 全部要求，MSRV 1.85 声明低于 lock 依赖要求

迁移计划 §1（`docs/RUST_MIGRATION_PLAN.md:23`）要求：“每个新增 Rust crate 必须包含真实实现、单元测试、集成测试、错误处理、结构化日志、性能测试、使用示例、技术文档；不接受空目录与 TODO 占位。”

- **`quant-gateway` 缺口**：
  - `Cargo.toml` **无 `tracing` 依赖、源码零日志调用**（无结构化日志）；
  - `rust/crates/quant-gateway/tests/` 目录**为空**（仅有 16 个模块内单测，没有独立集成测试文件；git 也不会跟踪空目录）；
  - **无 `benches/` 与 Criterion bench**；
  - `README.md` 无 Rust 代码使用示例（`quant-binance/README.md` 同样只有文字说明、无 Rust API 代码片段或 `cargo run` 示例；HL README `:86` 有一段 Rust 示例）。全仓 `cargo test` 的 doc-test 计数全为 0。
- **MSRV**：`rust/Cargo.toml` 声明 `rust-version = "1.85"`。直接依赖声明均 ≤1.85、本机 `rustc 1.101.0` 编译通过；但遍历 `Cargo.lock` 中全部已解包 registry manifest 发现：7 个 `icu_* 2.4.0` 传递依赖声明 `rust-version = "1.88"`，`wasip2 1.0.4` 为 1.87.0（wasm 专用），`criterion 0.8.2` 与 `idna_adapter 1.2.2` 为 1.86。完整 lock 图用 Rust 1.85 构建会因 `icu_*`/`idna_adapter` 失败。建议把 `rust-version` 改为与实际解析依赖一致的版本（或 pin 兼容的 `icu_*` 版本并加 MSRV CI job 验证），不要只留在 TODO 中声明 1.85 而不验证。

#### P2-M07（中 / Python 基线回退）新录制脚本未过 ruff 与 strict mypy，全库 `mypy .` 回退 10 个错误

- `scripts/record_p2_market_fixtures.py`（已随 `bf565dd` 提交，共 1438 行）实测：
  - `uv run --no-sync ruff check scripts/record_p2_market_fixtures.py` → **11 errors**（6 个可自动修复，含多处 `UP017` 建议 `datetime.UTC`）。
  - `uv run --no-sync mypy --strict scripts/record_p2_market_fixtures.py` → **10 errors**：行 249（`None` 赋 `str`）、503（缺返回类型标注）、530（`no-any-return`）、1025/1026/1032/1054/1064/1065（局部变量先前被推断为 `float` 后又赋 `list`/索引/`None + int`）、1235（dict value 类型冲突）。
- 全库 `uv run --no-sync mypy .` → **893 errors in 95 files**，较 P1 基线 **883 errors / 94 files**（迁移计划 §2 也写 883）回退 **+10 errors / +1 file**，增量全部来自该脚本。
- CI 的全库 ruff/mypy 为 `continue-on-error: true` 不直接阻塞，但 P1 在 `.github/workflows/ci.yml:50` 建立了新脚本纳入 `mypy --strict` 阻塞步骤的惯例，P2 未遵循也未修复基线回退。

---

## 2. 文档一致性核查（基于最新提交 `bf565dd`）

并行会话在 `bf565dd` 中已同步修订 `RUST_MIGRATION_PLAN.md`（新增 §9.2）与 `EXCHANGE_API_VERIFICATION.md`，消除了初查时的大部分文档滞后。仍残留以下不一致/夸大表述：

| 文件与位置 | 现状表述 | 需要修正之处 |
| --- | --- | --- |
| `docs/RUST_MIGRATION_PLAN.md:5, 86, 157` 及 §9.2 | 顶部与 §5 标 P2“已完成并通过全套质量门禁”，§9.2 记录 `cargo test` 165 passed、bench 数值等 | ① §9.2 未列 PyO3 `maturin develop` 后 pytest（而 `bf565dd` 提交本身该项失败，补丁尚在工作区未入库），“全套质量门禁通过”当前尚不成立；② 未披露 Python 录制脚本 ruff 11 / mypy 10 与 `mypy .` 回退；③ §1 要求的 `quant-gateway` 结构化日志/集成测试/bench 未满足即标整体完成（§9.2 末尾“未闭环事项统一登记在 TODO”引用了 TODO，方向正确，但 §1 硬约束的偏离应点名说明而非笼统标“已完成”） |
| `docs/p2/TODO.md:3` | “已完成内容见 `docs/RUST_MIGRATION_PLAN.md` §9” | §9 下分 §9.1/§9.2，建议直接指向 `§9.2` 更精确 |
| `docs/p2/TODO.md` P2-TODO-01 | “本地已提交到 `feature/rust-quant-engine`…未 push” | 对 `bf565dd` 属实（比初查时准确），但未说明工作区还有未提交的 P2-B01 parity 修复文件，推送前易漏提交 |
| `docs/p2/TODO.md` P2-TODO-03 | “新增的 Rust/macOS 矩阵 job” | `.github/workflows/ci.yml` 自 P1 起未变；`rust-arm64` 是 P1 就有的 `macos-14` **单 job**，不是新增矩阵 |
| `docs/p2/TODO.md` P2-TODO-09 | Binance `depth` weight “需以官方核实结果为准” | 核查文档与 `rest.rs` 权重表（2/5/10/20，7 档合法 limit）早已一致，可关闭该待核实项 |
| `rust/README.md:74-75` | “Recorded in an environment where Binance `aggTrade`/`markPrice` streams returned zero messages, so `trade`/`bookTicker` + REST `premiumIndex` were recorded instead” | 截至 21:45 仍未改，与重录后真实 fixture（含 184 条 `aggTrade`、15 条 `markPriceUpdate`，无 `trade`）及上方刚写的 “mid-stream aligned snapshot” 段落自相矛盾 |
| `fixtures/p2/README.md:86, 104, 129` | `exchange_info` 原始响应写为 `1,225,002` 字节（三处） | `fixtures/p2/binance_usdm/meta.json` 的 `response_bytes = 1223002` 且 `criterion` 文本为 `1223002 bytes`（相差 2,000 字节；README 内部与 `:142` 不一致）。另磁盘文件更大系 indent 格式化所致，README 对此解释无误 |

**已解决的原核查文档过期问题（肯定）**：`EXCHANGE_API_VERIFICATION.md` 的 `:29`（`lastUpdateId=12593338839746`）、`:43`（2922 条双路由流 + `aggTrade_markPrice_probe` 对照 0 vs 112）、`:51`（`meta` 含探测键）、`:83`（可直接拼接回放、丢 9 保留 130、`pu` 129/129 连续）、`:128`（HL 103 条完整行情、0 error）以及 R2/R3/R7 状态均已在 `bf565dd` 更新为最终重录事实，与代码和 fixture 一致。

---

## 3. 初查发现、已在评审过程中修复并验证通过的其它问题

以下问题在初查窗口存在，已由并行会话修复并经本人终态复跑验证通过，不再要求处理：

1. **Binance USD-M `U` 跳变误报 Gap（初查根因级阻断）**：真实 fixture 快照后 130 条保留事件中，后 129 条 **129/129 `U > prev_u+1`**（`U - prev_u` 最小 10、中位约 147–148、最大 693），但 **`pu == prev_u` 129/129 成立**。原 `check_delta` 先查 `U > last+1` 导致首条 delta 后即报 `expected=12593338847488, received=12593338847598, missing=110` 并作废簿（连带 11 个测试失败与 bench panic）。21:30:49 后 `BinanceUsdm` 分支改为以 `pu` 链为准（首事件允许 `U <= last` 重叠衔接快照），本人用 Python 独立模拟 130 条保留事件**全程 0 误判**，链末推进至 `last=12593339927869`；`fixture_replay.rs` 旧矛盾断言也已修正。
2. **`market-gateway` 编译 E0308、`mock_gateway` testkit 缺 `.await`（22 处）与 `parse_and_config` i32 越界**：均在 21:29 前修复，终态编译通过，测试全绿。
3. **clippy `unnecessary_sort_by` 与 `cargo fmt --check` 失败**：`messages.rs` 已改用 `sort_by_key(Reverse)`（`:331-332`）与 `sort_by_key`；21:37 完成全量格式化，终态 fmt 与 clippy `-D warnings` 均退出码 0。
4. **`quant-binance/README.md` 缺失**：21:37 已补齐，准确说明了双路由、`bookTicker` 可解码但不映射 `MarketEvent`、`@trade` 仅为兼容解析等边界。
5. **Binance `aggTrade`/`markPrice` 0 消息的环境问题（`P2-TODO-06`）**：根因确认为 Binance 2026-04-23 将 WS 拆为 `/public` 与 `/market` 路由（旧无路由 URL 只推 Public 组），非交易所停服；网关与录制脚本均已改为双路由，重录获得真实样本。
6. **应用层 `max_message_bytes` 检查与 Binance 429 惩罚 0ms 兜底**：已在 21:42 补上（残留问题见 H05 与 M01，不重复归入全量未修）。

---

## 4. 独立复核确认无问题 / 设计良好的方面

1. **公开行情红线合规**：`public_only_audit.rs` 对 4 个 crate/应用的 `src/` 静态扫描（凭证、签名、`listenKey`、`/fapi/v1/order`、`/exchange` 等 token 及受限环境变量读取），3 项测试全部通过；无任何签名、下单或 API Key 代码路径，符合阶段边界与迁移计划红线。HL REST `POST /info` 为公开查询，无密钥。
2. **Binance 路由、权重、符号过滤器正确**：`public_stream_url()` 走 `{ws}/public/stream?...`（depth/bookTicker），`market_stream_url()` 走 `{ws}/market/stream?...`（aggTrade/markPrice@1s），默认不含 `@trade`；`depth_weight` 2/5/10/20 与 7 档合法 limit 匹配官方；用 `X-MBX-USED-WEIGHT-1M` 校准令牌桶；`SymbolIndex` 仅收 `PERPETUAL && TRADING`，从 `PRICE_FILTER`/`LOT_SIZE`/`MIN_NOTIONAL` 取过滤步长而非 precision；价格数量 `Decimal` 精确解析，快照剔 `qty=0`、delta 按 `qty=0` 删档并经构造器 `validate()` 强校验。
3. **同步状态机与盘口策略拆分清晰**：`DepthSynchronizer` 显式 `with_policy(..., BinanceUsdm)`；`HyperliquidSnapshotOnly` 全量替换拒绝 delta；`GapEvent` 携带 `InvalidateBookAndSuspendSignals`。共享层有界队列、SplitMix64 整数抖动退避、令牌桶与 `ConnectionMonitor` 实现整洁；`unsafe_code = "forbid"` 全 workspace 生效；`RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 通过。
4. **HL 基础协议与解析健壮**：订阅信封正确带 `method/subscribe` 外壳；应用层 `ping`/`pong` 心跳与超时重连有效；`funding` 标 `is_settled=false`、`next_funding_time=None` 符合预测费率语义；`normalize_perp_coin` 白名单 `[A-Za-z0-9:_.-]` 排除了空白、控制字符与引号，因此 `subscription_frame` 直接 `format!` 拼 coin 在配置链路下不构成实际 JSON 注入（仅建议后续用 `serde_json::json!` 提升代码整洁度）。
5. **CLI 与 fixture 数据质量**：
   - 独立 Python 复算确认 Binance WS 2922 条 `recv_ts_ns` 0 逆序（public 2723、market 199；`bookTicker` 2584、`aggTrade` 184、`depthUpdate` 139、`markPriceUpdate` 15），对照探测 `legacy_unrouted=0` vs `market_routed=112` 证据扎实；HL WS 103 条（`subscriptionResponse` 3、`l2Book` 3、`trades` 51/196 笔、`activeAssetCtx` 45、`pong` 1，0 error）。
   - CLI 离线回放 JSON summary 走 stdout、日志走 stderr，实测 Binance 产出 330 事件（1 snapshot + 130 deltas + 184 trades + 15 funding）0 gap / 0 drop，HL 产出 245 事件（4 snapshots + 196 trades + 45 funding）0 drop，退出码均为 0。

---

## 5. 终态质量门禁实测汇总

> 除特别标注 `bf565dd` 单独态的行外，以下均为 **21:45 在 HEAD `bf565dd` + 工作区未提交 `BinanceLegacy` 补丁** 上本人亲自执行的结果。

| 门禁项 | 命令 | 实测结果 | 对比 / 说明 |
| --- | --- | --- | --- |
| Rust fmt | `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | **PASS**（0） | 满足 CI |
| Rust clippy | `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | **PASS**（0） | 满足 CI |
| Rust 全量测试 | `cargo test --manifest-path rust/Cargo.toml --workspace --no-fail-fast` | **PASS：165 passed / 0 failed** | doc-tests 均为 0 用例；分布见下 |
| PyO3 重编后 pytest（当前工作区） | `maturin develop` → `pytest tests/ -q -m "not live"` | **PASS：631 passed, 8 deselected** | 恢复 P1 基线；补丁**尚未 commit** |
| PyO3 重编后 pytest（仅 `bf565dd`） | 在不含工作区补丁的 `bf565dd` 上执行同样两步 | **FAIL：1 failed, 630 passed** | 失败于 `test_orderbook_snapshot_delta_gap_and_recovery_parity`；**单独 push `bf565dd` 必红** |
| Criterion bench | 对 3 个 bench 目标显式 `--bench <name> -- --warm-up-time 1 --measurement-time 2` | **全部通过，无 panic** | 早先 `cargo bench -- --quick` 报 101 仅因未指定 `--bench` 目标导致 lib 测试 harness 拒绝 `--quick` 参数 |
| `cargo audit` | `cargo audit --file rust/Cargo.lock` | **PASS**（0） | 0 漏洞，1 条允许告警 `chrono 0.4.46` unmaintained（RUSTSEC-2026-0543，无修复版） |
| `cargo doc` | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` | **PASS**（0） | — |
| Python 全库 mypy | `mypy .` | **893 errors in 95 files** | **较 P1 基线 883/94 回退**（CI 非阻塞，增量全在录制脚本） |
| 录制脚本 ruff / strict mypy | 针对 `scripts/record_p2_market_fixtures.py` | **11 ruff errors / 10 mypy errors** | 未过 P1 新文件严格口径（M07） |
| 真网在线冒烟 / soak | 未执行 | **未验证** | `TODO.md` P2-TODO-05/07 已声明；现仅有 mock 与离线 fixture |

### 5.1 `cargo test --workspace` 165 项分布

| Crate | 构成 | 小计 |
| --- | --- | --- |
| `market-gateway` | `cli_integration` 4 + `public_only_audit` 3 | 7 |
| `quant-binance` | lib 26 + `fixture_replay` 9 + `mock_gateway` 7 + `parse_and_config` 8 + `sync_state_machine` 8 | 58 |
| `quant-hyperliquid` | `config` 3 + `fixtures` 8 + `gateway_ws` 7 + `messages` 10 + `rest` 6 + `symbols` 8（lib 单测 0） | 42 |
| `quant-core` | lib 17 + `golden_parity` 9 | 26 |
| `quant-events` | lib 4 + `golden_events` 2 | 6 |
| `quant-gateway` | lib 单测 16（无独立集成测试） | 16 |
| `quant-orderbook` | lib 单测 10（注：新增 `BinanceLegacy` 后未新增独立单测，复用现有测试集） | 10 |
| **合计** | | **165** |

### 5.2 Criterion 基准实测参考值（快照 `ed961686…` 测得，21:42 改动仅涉及文本长度上限检查，对解析/应用热路径无结构性影响）

| Benchmark | 实测区间 | 口径说明 |
| --- | --- | --- |
| `binance/parse_depth_update` | `[2.362, 2.402, 2.455] ms` | 单迭代循环 139 帧的批耗时（折合约 17 µs/帧），报告未标批量数 |
| `binance/apply_synced_delta` | `[866.4, 879.4, 895.4] µs` | 单迭代应用 130 条 delta 的批耗时（快照在计时外构建） |
| `apply_snapshot_500_levels` | `[92.5, 94.0, 95.8] µs` | `quant-orderbook` 快照应用 |
| `parse_l2book_ws` | `[48.8, 50.1, 52.1] µs` | HL 单条 `l2Book` 帧解析 |
| `apply_snapshot_replacement` | `[1.62, 1.65, 1.68] µs` | HL 全量快照替换 |

---

## 6. 提交与 P3 建议（最小行动清单）

### 6.1 推送开发分支前必做

1. **先把工作区的 P2-B01 修复补丁提交入库**：`git add rust/crates/quant-orderbook/src/lib.rs rust/crates/quant-py/src/lib.rs`（或并入/追加提交到 `feature/rust-quant-engine`），确保推送的 commit 树包含 `BinanceLegacy` 后重跑一次 `maturin develop` + `pytest tests/ -m "not live"`（631 passed）与 `cargo test --workspace`（165 passed）。**不要只 push 当前的 `bf565dd`。**
2. **强烈建议随本次一并修的高优先级项**（代码量都不大，但直接决定下游盘口与信号正确性）：
   - **H03**：Binance 两处 Session 接住 `monitor.on_message` 返回值并 `emit_connection_state`（几行改动即可消除下游永久信号抑制风险）。
   - **H02**：回放 `monotonic_ns` 去掉 `* 1_000_000`；回放队列满时显式报错/发 Gap 而非静默继续 Synced。
   - **H05 第 2 点**：Binance 超 `max_message_bytes` 的 depth 帧不要静默跳过，改为 `mark_resync` 或断开重连（同理建议 H01 至少做到收到 `error` 帧时断链重连重订阅，而不是无感忽略）。
3. **修复录制脚本与基线（M07）**：`ruff check --fix` + 手工修剩余项使脚本 ruff 0 错误、`mypy --strict` 通过，让全库 `mypy .` 回到 ≤883 errors。
4. **低成本修正剩余项**：MSRV 声明与 lock 对齐（M06）、`parse_retry_after_ms` 非有限/负值返回 `None`（M01）、`pu` 缺失不当 0（M05）、`rust/README.md:74-75` 与 `fixtures/p2/README.md` 字节数及 `TODO.md` P2-TODO-03/09 的残留表述（§2）；在迁移计划 §9.2 中如实记录脚本 lint/mypy 与 `quant-gateway` 相对 §1 的未达标项，不要用“全套质量门禁通过”一笔带过。
5. **后续推送授权**：本地提交/推送开发分支、是否合并 `main` 均属 `TODO.md` A 类待用户确认项。本次评审未执行任何 push，远端分支 `origin/feature/rust-quant-engine` 仍在 P1 的 `a2d2065`，`main` 保持 `4363b3e`。

### 6.2 是否可进入 P3

- **Binance 序列链专项条件已满足**：真实录制数据上 `pu` 链同步稳定（130 delta 0 gap），迁移计划第 128 行的专项暂停条款不再触发。
- **进入 P3（共享内存 IPC）前建议至少完成**：
  1. 确认包含 P2-B01 补丁的 commit 全门禁绿（含重编 PyO3 后 pytest）；
  2. 修复 **H01（HL 订阅假健康）与 H03（Binance 恢复事件漏报）**——P3 的信号抑制直接消费 `ConnectionState`/`GapEvent`，网关侧状态上报不准会直接把错误传导到策略层；
  3. 处理或明确接受 **H04**（多 symbol 串行快照阻塞与重试耗尽 exit 0），并做一次**真实公开端点在线冒烟**（P2-TODO-07，`--duration-secs 30` 两家各一轮），验证非 mock 网络下的订阅确认、快照对齐与心跳表现。

---

## 7. 评审后修复与复核记录（2026-12-31 收口）

> 本节由 P2 实现方在收到 §1–§6 评审意见后补充，记录**已闭环项**与**仍保留项**及其实测证据。评审方原报告正文未改动。

### 7.1 已修复并复核的问题

| ID | 原问题 | 修复内容 | 复核证据 |
| --- | --- | --- | --- |
| **P2-B01**（阻断） | 默认序列策略漂移导致重编 PyO3 后 pytest 1 failed | `quant-orderbook` 新增 `SequencePolicy::BinanceLegacy`（P1 语义），`quant-py` 的 `PySequenceValidator` / `PyL2OrderBook` 显式改用 `BinanceLegacy`；Rust 网关继续使用 `BinanceUsdm` | `maturin develop` 后 `uv run --no-sync pytest tests/ -q -m "not live" --basetemp=.pytest_tmp` → **631 passed, 8 deselected, 1 warning**（`tests/test_rust_core_parity.py` 18 passed）；`cargo test --workspace` → **166 passed / 0 failed / 0 ignored** |
| **P2-H01**（高） | HL `error` 帧被忽略、不断链不重订阅，订阅未确认即报 `Connected` | `Session` 记录 `subscription_error`；收到 `Error` 帧后保持连接读完当前帧即返回 `ConnectionEnd::Failed`，由外层按退避重连并重发全部订阅；`run_connection` 起始清空状态 | `quant-hyperliquid/tests/gateway_ws.rs` 测试改写为 `error_frame_triggers_resubscribe_while_bad_payloads_and_unknown_channels_are_tolerated`：断言 `stats.connects==2`、`stats.reconnects==1`、`stats.disconnects==2`、`partition.connected_count()==2`、状态序列含 `Reconnecting`，重连后坏帧/未知频道/未订阅 coin 被容忍且正常快照继续发布；`gateway_ws` 7 passed |
| **P2-H02**（高） | 回放 `monotonic_ns` 被 `* 1_000_000` 放大；回放队列满静默丢事件 | `quant-binance` 回放与 bench 的 `monotonic_ns` 改为直接使用纳秒值；回放结束若 `stats.queue_drops > 0` 返回 `GatewayError::Desync`（`fixture replay event queue overflow ...; replay aborted`） | 新增 `fixture_replay::replay_aborts_instead_of_silently_dropping_events_on_a_full_queue`（容量 1 队列期望 `Err`）通过；真实 fixture 回放 `events=330 / dropped=0` |
| **P2-H03**（高） | Binance 两处 Session 丢弃 `monitor.on_message` 返回值，`Degraded→Connected` 恢复事件漏发 | 两处 `Session` 新增 `note_message(now)`，统一消费 `on_message` 返回值并 `emit_connection_state(..., recovered, None)`；替换全部 8 处裸调用 | `quant-binance/tests/mock_gateway.rs` 7 项通过（含心跳/分区恢复场景）；`cargo test -p quant-binance --all-targets` 59 passed |
| **P2-H05**（高，第 1/2 点） | `max_message_bytes` 仅配置未生效；超限帧静默跳过 | 两家适配器均以 `connect_async_with_config` + `WebSocketConfig{max_message_size, max_frame_size}` 建连，并在文本处理入口做长度检查（超限计 `protocol_errors`/`errors` 并 warn 丢弃）；同时裁决 H05 建议的“超限 depth 帧改为 resync”暂不引入（保持与 Python 旧适配器一致的丢弃语义，超限由协议层断开兜底） | `gateway_ws` / `mock_gateway` 覆盖超限帧不崩溃；clippy/warnings 无未使用配置 |
| **P2-M01**（中） | `Retry-After` 负值/非有限解析为 0；`load_symbol_index` 限速未退避 | `parse_retry_after_ms` 非有限/负值返回 `None`（测试新增 `"-5"`/`"inf"`/`"NaN"`）；429/418 的 `retry_after_ms` 至少 `1ms`；Binance `load_symbol_index` 的 `RateLimited` 分支消费退避并取 `max(backoff_delay, retry_after_ms)` | `quant-gateway` 16 passed；`quant-binance` 59 passed |
| **P2-M04**（部分） | HL 非 2xx 与时间戳量级校验 | 核对确认 HL REST 非 2xx 已区分 `Protocol`/`Transport`（本不再改）；R8 时间戳量级校验**未实现**，保留登记 | 见 §7.2 |
| **P2-M07**（中） | 录制脚本 ruff 11 错误 / strict mypy 10 错误，全库 mypy 回退到 893/95 | `scripts/record_p2_market_fixtures.py` 修复（`datetime.UTC`、`TimeoutError`、SIM102、类型标注补全、`# type: ignore` 清理等）并 `chmod +x` | `ruff check scripts/record_p2_market_fixtures.py` → All checks passed；`mypy --strict scripts/record_p2_market_fixtures.py` → Success；全库 `mypy .` 回到 **883 errors in 94 files**（P1 基线） |
| **P2-M08**（中） | README/fixture 字节数/TODO 残留表述与迁移计划 §9.2 口径 | 已同步 `rust/README.md`（HL error 重连重订阅、双路由 fixture 说明）、`rust/crates/quant-hyperliquid/README.md`、`fixtures/p2/README.md`（`1,225,002`→`1,223,002`，与 meta 实测 `response_bytes=1223002` 一致）、`docs/p2/EXCHANGE_API_VERIFICATION.md`、`docs/RUST_MIGRATION_PLAN.md` §9.2、`docs/p2/TODO.md`（06/09/10 关闭、新增 12/13/14） | 文档内数字与 `fixtures/p2/*/meta.json` 一致；迁移计划 §9.2 如实记录未达标项与待确认事项 |
| **验证脚本/Cli** | `market-gateway` CLI 覆盖了 venue 默认限速；`unsafe_code` 未在全应用 forbid；队列过小导致回放丢事件 | CLI 仅覆盖 `queue.capacity`，保留 Binance 2400/min 与 HL 1200/min 默认；`market-gateway` 两个源文件加 `#![forbid(unsafe_code)]`；`cli_integration` 队列容量提升到 4096 并断言 `dropped == 0` | `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **166 passed**；CLI 两 venue 回放 `dropped=0`、`gap_events=0` |
| **文档/代码一致性** | Binance 序列规则说明与实际 `pu` 链语义不一致 | 更新 `docs/RUST_MIGRATION_PLAN.md` §9.2 决策说明（`BinanceUsdm` 以 `pu` 链为连续性键，Spot 用 `U==prev_u+1`，Legacy 保留给 `quant-py`）；删除 `fixture_replay` 中不再成立的 `U==prev_u+1` 断言；`sync_state_machine` 缺口测试改为破坏 `pu` 链并断言 `expected=101, received=102` | 相关测试通过；`EXCHANGE_API_VERIFICATION.md` 标注 R2/R3/R7 已解决 |

### 7.2 仍保留（未在本次修复，已登记 `docs/p2/TODO.md`）

| 项 | 说明 | 处置 |
| --- | --- | --- |
| **P2-H04** | Binance 快照 REST 请求在 WS 读循环内对单 symbol 串行 `.await`，多 symbol 时阻塞其他 symbol 消息/心跳 | 已列 `P2-TODO-13(a)` 与 `P2-TODO-14(a)`；计划在 P3 前改为独立快照任务 |
| **P2-M02** | Hyperliquid `trade_id` 仅取裸 `tid`（与 Python 旧适配器一致），未拼 venue 前缀 | `P2-TODO-14(c)`；是否改动需与下游事件 schema 一并确认 |
| **P2-M03** | Hyperliquid `MessageContext` 为空结构体，逐笔取本地时钟而非复用帧接收时间 | `P2-TODO-14(c)`；属性能优化与时间语义细化，非正确性阻断 |
| **P2-M04（R8）** | 时间戳量级校验未实现（仅依赖 `from_epoch_ms` 精确放大） | `P2-TODO-14(d)` |
| **P2-M05** | Binance 深度事件缺 `pu` 时按 0 走 legacy 分支；`st` 字段未校验 | `P2-TODO-14(b)`；真实录制数据 139/139 帧均带 `pu`，暂以保守兼容为先 |
| **P2-M06** | `quant-gateway` 无 Criterion bench / 独立 `tests/` / 实际 `tracing` 调用；workspace `rust-version = "1.85"` 与 lock 传递依赖要求 1.88 不一致 | `P2-TODO-14(e)` 与 `P2-TODO-04` |
| **P2-TODO-12** | HL coin 大小写不做自动规范化（要求传交易所原样 coin） | 待确认是否基于 `/info meta` 启动校验 |
| **P2-TODO-13(b)** | 重连预算耗尽后 `run()` 返回 `Ok(stats)`，CLI 退出码 0，未区分正常关闭与重试耗尽 | 待确认是否改为显式错误/非零退出码 |
| **P2-TODO-05/07** | 未做真实公开端点长时 soak 与 30s 在线冒烟 | 属用户授权/网络环境确认项 |

### 7.3 复核结论

- **阻断与高优先级项**：B01、H01、H02、H03、H05 已在工作区修复并通过对应测试；H04 为多 symbol 性能/时序问题，已确认不影响单 symbol 真实 fixture 正确性，明确转入 P3 前处理。
- **门禁状态（修复后，工作区）**：`cargo fmt --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **166 passed / 0 failed / 0 ignored**；`cargo audit --file rust/Cargo.lock` 0 漏洞 1 allowed（`chrono` unmaintained）；`maturin develop` 后 `pytest tests/ -q -m "not live"` **631 passed**；全库 `mypy .` **883 errors in 94 files**（P1 基线）；录制脚本 `ruff` 0 错误、`mypy --strict` 通过。
- **推送/合并**：均未执行，保留在 `docs/p2/TODO.md` A 类待用户确认；包含本 §7 修复的提交需由用户确认后再推送 `feature/rust-quant-engine`。
- **对评审 §6.2 的回应**：P3 前置建议中第 1、2 项已满足；第 3 项（H04 与真实在线冒烟）已明确登记 TBD，建议在 P3 启动前完成一次 30s 真实公开行情冒烟（不改动自动门禁的离线可重复性）。
