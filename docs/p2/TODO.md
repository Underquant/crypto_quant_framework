# P2 开放式 TODO（需用户确认或被环境阻塞的事项）

> 本文件记录 P2 阶段**未自动执行**的事项：凡是需要用户逐项确认、或受当前录制/网络环境限制而无法在本轮闭环的内容，均在此登记，避免被静默忽略。已完成内容见 `docs/RUST_MIGRATION_PLAN.md` §9 与 `docs/p2/` 其余文档。

## A. 需要用户确认后才能执行（本轮按要求跳过）

| ID | 事项 | 当前状态 | 需要用户确认什么 |
| --- | --- | --- | --- |
| P2-TODO-01 | 将 P2 提交推送到远端分支 `feature/rust-quant-engine` | 本地已提交到 `feature/rust-quant-engine`（见 `git log`），**未 push**（`main` 保持不动） | 是否允许推送开发分支；是否需要同时开 PR |
| P2-TODO-02 | 是否把 P2 合并进 `main` 或打 tag | 未执行任何合并/打标 | 合并时机与目标分支策略 |
| P2-TODO-03 | GitHub Actions 远端实跑（现有 Rust job：`rust-arm64` on `macos-14` 等） | 仅本地验证；本轮不触发远端 CI | 是否需要推送后观察远端 CI 结果并修复环境差异 |
| P2-TODO-04 | `Cargo.toml` MSRV 声明与真实最低版本对齐（P1 评审遗留） | 仍声明 `rust-version = "1.85"`，未在 1.85 单独验证 | 是补 MSRV CI job 还是把声明改为实测最低版本 |
| P2-TODO-05 | 长期在线运行（> 24h）的实盘公开行情稳定性验证 | 仅做离线 fixture 回放与 mock server 集成测试；未做长时真实在线 soak | 是否允许在本机/服务器上做长时间真实公开行情连接验证及预算 |

## B. 环境限制导致未完成（可重录后补齐）

| ID | 事项 | 原因 / 证据 | 后续动作 |
| --- | --- | --- | --- |
| P2-TODO-06 | ~~Binance `aggTrade` 与 `markPrice@1s` 流真实 fixture~~ **已解决（2026-12-31 重录）** | 早期 0 消息的原因是旧 `/stream` 路由自 2026-04-23 起只推 Public 组，并非流停服；改为 `/public`（depth/bookTicker）+ `/market`（aggTrade/markPrice@1s）双连接后已录到真实样本（2922 条，含 aggTrade 184、markPriceUpdate 15），见 `fixtures/p2/README.md` §1 | 后续若需更多样本可调长 `WS_MIN_RECORD_SECONDS` 重录；录制脚本勿并发运行 |
| P2-TODO-07 | Real-network 冒烟（非 mock）跑通 `market-gateway` 连接 Binance/Hyperliquid 公开端点 | 本地网络可访问（REST 约 0.2-6s 延迟），但未纳入自动门禁（离线可重复性优先） | 由人工或单独 live 测试任务执行 `market-gateway --venue ... --duration-secs 30` 并记录 |

## C. 待官方文档/合规确认的研究项

| ID | 事项 | 说明 |
| --- | --- | --- |
| P2-TODO-08 | HIP-3（builder-deployed perps）命名与 `dex` 查询规则 | `quant-hyperliquid` 仅做保守识别（coin 含 `:` 视为 builder perp），未实现特殊订阅/解析；待 `docs/p2/EXCHANGE_API_VERIFICATION.md` 官方核实后决定是否扩展 |
| P2-TODO-09 | ~~Binance `depth` 各 `limit` 精确 weight 与 `exchangeInfo` weight~~ **已核实** | 官方文档核查已确认 depth limit 5/10/20/50→2、100→5、500→10、1000→20，与 `quant-binance/src/rest.rs` 常量一致；`exchangeInfo` weight=1 | 无需后续动作，仅随官方文档更新复核 |
| P2-TODO-10 | ~~Hyperliquid `/info` 权重与 WS 订阅/连接上限~~ **已核实** | 官方核查：`meta/metaAndAssetCtxs/perpDexs`=20、`l2Book`=2，REST 合计 1200 weight/min；WS 限 10 连接/30 新建每分钟/1000 订阅/2000 出站 msg/min；`RateLimitConfig::hyperliquid_default()` 与 CLI 已保留该默认值 | 官方页面若更新时同步常量 |
| P2-TODO-11 | NautilusTrader（LGPL-3.0）等 P6 候选依赖的合规决策 | P0 已记录，本轮不引入任何 LGPL 代码；需用户/法务确认是否允许作为构建期依赖 |
| P2-TODO-12 | Hyperliquid coin 名称大小写/规范名处理 | `HyperliquidConfig::validate` 只校验字符形状，不自动把 `btc` 规范化为 `BTC`；若用户通过 `--symbols btc` 传入小写，配置校验通过但可能与交易所推送的 `BTC` 不匹配而被视为未订阅（日志会提示）。当前要求在 CLI/配置中使用交易所原样 coin（如 `BTC`、`kPEPE`、`xyz:TSLA`） | 是否引入基于 `/info meta` 的启动校验/规范化，或直接拒绝非规范大小写 |
| P2-TODO-13 | 多 symbol 场景与重连预算耗尽语义 | (a) Binance 快照 REST 请求在读循环内对单 symbol 串行 await，多 symbol 时可能延迟其他 symbol 的消息处理与陈旧判定；(b) 重连次数耗尽后 `run()` 返回 `Ok(stats)`，`market-gateway` 退出码为 0（当前文档已说明），未区分“正常 shutdown”与“重试耗尽” | 是否需要改为每 symbol 独立快照任务，以及是否将重试耗尽改为显式错误/非零退出码 |

## D. 评审遗留非阻断项与后续阶段

| ID | 事项 | 当前状态 | 需要确认什么 |
| --- | --- | --- | --- |
| P2-TODO-14 | 独立评审遗留的非阻断项（已完成 B01/H01/H02/H03/H05/M01/M07 及文档修复，详见 `docs/P2_REVIEW.md` §7） | **仍保留**：(a) Binance 快照 REST 串行 `.await` 在 WS 读循环内（多 symbol 时延迟其他 symbol 的心跳/陈旧判定）；(b) Binance 深度事件缺 `pu` 被当作 0 走 legacy 分支、`st` 字段未校验；(c) Hyperliquid `trade_id` 仅用裸 `tid`（与 Python 旧适配器一致）、`MessageContext` 为空结构体逐笔重新取本地时钟；(d) Hyperliquid 400/非 2xx 已区分 Protocol/Transport、但 R8 时间戳量级校验未实现；(e) `quant-gateway` 无 Criterion bench / 独立 `tests/` 文件与 tracing 调用（迁移计划 §1 交付项） | 是否在 P3 之前补齐（尤其 (a) 异步快照任务改造），或在 P3 中一并处理 |

后续阶段（不属于 P2 交付）：

- P3：Rust 执行网关（签名下单、私有 WebSocket、订单状态机）——本轮严格只做公开行情，未写任何签名/下单代码。
- P4：行情落盘 schema 与回放；P5+：策略/组合/风控迁移与 IPC（见 `docs/RUST_MIGRATION_PLAN.md`）。

## E. 验证方式

- 每次改动后检查本文件是否应更新；P2 收口时所有 A 类条目应经用户确认后再执行，B/C 类条目应至少保留负责人/触发条件。
- 本文件不作为"测试跳过"的借口：P2 的主链路测试（fixture 回放、mock WS/HTTP 的同步/缺口恢复/重连/限速/心跳、符号规范化、配置校验）必须真实运行并通过，禁止以 TODO 名义 skip 核心断言。
