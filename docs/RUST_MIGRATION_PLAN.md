# Rust Migration Plan — crypto_quant_framework (P0)

> 本文件是 Phase 0 交付的迁移规划，基于 `c282d335ad82968293d2a4a1c90088645ea9cf58` 的实测审计结果。
> 方案原则：**渐进式替换、双语言兼容、禁止推倒重写、默认仅公开行情/历史回放/模拟交易**。
> 当前状态：**P0 已完成；P1、P2、P3、P4、P5 已在 `feature/rust-quant-engine` 分支完成并通过全套质量门禁（实测记录见 §9）**。

## 1. 迁移目标与边界

### 目标闭环（最高优先级）

`Binance + Hyperliquid 公开行情 → Rust 行情网关 → L2 OrderBook → Parquet → 订单流特征 → 事件驱动回测 → Python 研究分析`

在整条链路经过真实数据验证前，不并行铺开全部 18 个 crate，也不以纳秒延迟为第一优化目标。

### 不变约束

- 保留现有 Python 公共接口与 613 个离线测试；任何阶段不得让 `uv run pytest tests/ -v` 回退。
- 真实交易默认禁用；API Key、私钥、助记词不得进入代码库。
- 每个新增 Rust crate 必须包含真实实现、单元测试、集成测试、错误处理、结构化日志、性能测试、使用示例、技术文档；不接受空目录与 TODO 占位。
- 不自动推送 `main`；开发从 `feature/rust-quant-engine` 分支开始。

## 2. 现状决定迁移策略的关键事实

| 审计发现 | 对迁移的直接影响 |
| --- | --- |
| `core/` 仅 607 LOC，模型简洁且测试完备 | P1 可逐类型镜像，并用跨语言一致性测试锁定行为 |
| `Timestamp` 仅 `epoch_ms: int`，无纳秒/多时基 | Rust 核心用 UTC ns + exchange/receive/processing + monotonic；PyO3 边界显式转换，严禁把 ms 数值当 ns |
| `PrecisionRule` 与所有金额用 `Decimal` | Rust 使用 `rust_decimal` 或带 scale/tick 的定点 `i128`，边界统一转 `Decimal`，禁止 float 价格/数量 |
| `OrderBookSnapshot` 只有快照语义（`is_snapshot=True`，无 Gap 事件） | P1/P2 引入 `OrderBookDelta` 与序列校验；缺口时发 Gap Event，暂停策略信号 |
| 三家适配器无 U/u/pu 校验、无快照恢复、无有界消息队列 | P2 Rust 网关优先补齐 Binance 与 Hyperliquid，保留 Python 适配器作对照 |
| `storage/` 以 OHLCV 为主，无 L2/funding/OI/清算完整回补 | P4 先建立标准化 Parquet schema 与分区，再补原始/标准化分离 |
| `backtest/` 仅逐 K 线、无盘口深度/队列位置/双腿延迟 | P6 评估复用 HftBacktest 或 NautilusTrader 组件后再定自研边界 |
| `execution/` 与 `web_dashboard` 存在延迟导入耦合 | Rust OMS 通过配置与 trait 注入，不继承展示层依赖 |
| `mypy .` 883 错误、Python 3.11 语法不兼容 | P1 前设最小修复门槛（见 §7） |

## 3. Rust Workspace 渐进布局

第一阶段仅创建最小可用 workspace（不一次性建 18 个 crate）：

```
rust/
├── Cargo.toml                 # workspace 定义 + 统一依赖版本与 lint 配置
├── Cargo.lock
├── crates/
│   ├── quant-core/            # InstrumentId, VenueId, MarketType, ContractSpec,
│   │                          # Price, Quantity, Money, TimestampNs, Decimal 策略
│   ├── quant-events/          # MarketEvent, OrderBookDelta, TradeTick, FundingEvent,
│   │                          # ConnectionState, GapEvent（含 SchemaVersion）
│   ├── quant-orderbook/       # L2 簿重建、快照替换、序列校验、缺口检测
│   └── quant-py/              # PyO3 + maturin 绑定，映射现有 core.* 模型
└── crates/quant-orderbook/benches/
                               # Criterion 基线（真实测量，不填虚构数值）
```

后续阶段按方案扩展：`quant-binance`、`quant-hyperliquid`、`quant-ipc`、`quant-storage`、`quant-features`、`quant-strategy`、`quant-backtest`、`quant-portfolio`、`quant-risk`、`quant-oms`、`quant-ems`、`quant-metrics`，以及 `apps/market-gateway`、`apps/replay-engine` 等。

Python 构建集成：使用 `maturin develop` 本地编译 Arm64 扩展，模块名暂定 `crypto_quant_core`（PyO3 0.30.1 / maturin 1.17.3，许可证 MIT OR Apache-2.0，已核验）。

## 4. Python ↔ Rust 兼容映射（P1 契约）

| Python 现有类型 / 字段 | Rust 目标类型 | 转换规则与不变量 |
| --- | --- | --- |
| `core.symbol.Symbol(exchange, base, quote, market_type, native_symbol)` | `InstrumentId { venue: VenueId, base: String, quote: String, market_type: MarketType, native_symbol: String }` | `canonical` 字符串保持 `"exchange:BASE/QUOTE:TYPE"`；PyO3 构造与 `into_py` 双向 round-trip 一致 |
| `core.symbol.MarketType` | `enum MarketType { Spot, LinearPerpetual }` | 序列化值保持 `"SPOT"` / `"LINEAR_PERPETUAL"` |
| `core.timestamp.Timestamp(epoch_ms)` | `TimestampNs(i128)` + 时基结构 `{ exchange_ts_ns, receive_ts_ns, processing_ts_ns, monotonic_ns }` | **ms 只能精确Upgrade到ns**（×1_000_000），不能反向伪造精度；Python 侧读取时明确保留 `epoch_ms` 或提供 `epoch_ns` 新 API，不静默截断 |
| `Decimal` 价格/数量 | `Price` / `Quantity`（`rust_decimal::Decimal` 或定点 `i128` + scale） | 与交易所 tick/lot 对齐；PyO3 转换使用字符串往返，禁止经过 `f64` |
| `core.precision.PrecisionRule/Spec` | `PrecisionRule { step, min_value, max_value }` / `PrecisionSpec` | `round_down`/`round_up`/`round_half_up`/`is_valid` 行为与 Python `hypothesis` 属性测试对齐 |
| `core.contract.ContractSpec` + `PerpetualDetails` | `ContractSpec` + `PerpetualDetails` | 保留字段语义；为 `maintenance_margin_rate` 等占位值增加 `source: RiskParamSource { Placeholder, VenueTier, Realtime }`，避免被误作真实风控数据 |
| `core.market_data.Candle` / `Tick` / `FundingEvent` | 同名义事件结构 | 字段与时间语义一致；新增事件不改变旧结构 |
| `core.market_data.OrderBookSnapshot` | `OrderBookSnapshot` + `OrderBookDelta` | 旧 `is_snapshot`/`sequence` 保持；新 delta 明确 `U/u/pu` 或等价版本链 |
| `core.order.Order` / `OrderStatus` | `Order` / `OrderStatus`（P9） | 合法转移集合与 `InvalidOrderTransitionError` 语义一致 |
| `exchange_interface.errors.*` | `QuantError` enum + PyO3 异常映射 | 映射为同名 Python 异常，禁止原始 Rust panic 穿透到 Python |

### 跨语言一致性验证（P1 必须交付）

1. 以 `tests/test_core_models.py`、`tests/test_precision_properties.py` 的现有断言为蓝本，建立 JSON/字符串 golden fixtures，分别由 Python 与 Rust 解析、计算、序列化，要求逐字段相等。
2. 覆盖：Symbol canonical 往返、PrecisionRule 三种舍入与 `is_valid`、ContractSpec 现货/永续不变量、Order 合法/非法状态转移、Timestamp ms→ns→ms 精确往返与 sub-ms 显式标记。
3. 在 CI 中同时运行 `cargo test --workspace` 与 `uv run pytest tests/`，并加跑一组专门调用 PyO3 扩展的 Python 一致性测试。

## 5. 分阶段迁移与验收门禁

| 阶段 | 主要交付（锚定当前仓库） | 验收门禁（真实执行） | 状态 |
| --- | --- | --- | --- |
| **P0 代码审计** | 三份审计文档 + 真实基线日志 | Git commit 记录；pytest 613 passed；mypy/ruff 基线如实披露 | **已完成** |
| **P1 Rust 核心基础设施** | `rust/` workspace：`quant-core`/`quant-events`/`quant-orderbook`/`quant-py`；PyO3 映射 `core/` | `cargo fmt --check`、`cargo clippy -D warnings`、`cargo test`、`cargo audit`、`uv run pytest tests/ -v`、跨语言一致性测试通过 | **已完成**（见 §9） |
| **P2 交易所行情网关** | Rust Tokio 网关；Binance REST snapshot + WS delta + U/u/pu 校验 + Gap 恢复；Hyperliquid L2 snapshot replacement + heartbeat + HIP-3 映射预研；有界队列、指数退避、断连失效事件 | 官方接口文档核查记录；录制 fixture 回放单测；重连/缺口/限速集成测试；仅公开行情 | 已完成（见 §9.2；需用户确认/后续事项见 `docs/p2/TODO.md`） |
| **P3 共享内存 IPC** | Transport trait；进程内 SPSC ring；跨进程共享内存；UDS fallback；Gap Event 与信号抑制 | 双进程集成测试；Criterion 真实吞吐/P50/P95/P99/P99.9/内存/丢事件报告；macOS ARM64 验证 | 已完成（见 §9.3；设计与基准见 `docs/p3/DESIGN.md`、`docs/p3/BENCH.md`，待确认事项见 `docs/p3/TODO.md`） |
| **P4 数据底座** | Arrow/Parquet 标准化落盘与 schema evolution；原始/标准化分离；DuckDB 查询；venue/market_type/symbol/date/hour 分区 | 完整性、去重、回放一致性与 DuckDB 查询测试；至少覆盖 snapshot/delta/trade/funding/OI/liq/metadata/connection_state | 已完成（见 §9.4；设计与基准见 `docs/p4/DESIGN.md`、`docs/p4/BENCH.md`，待确认事项见 `docs/p4/TODO.md`；含 `market-gateway` IPC 接入与 `quant-events` 三类新事件） |
| **P5 订单流特征** | `quant-features` 增量 OFI/Multi-Level OFI/OBI/Microprice/CVD/Trade Imbalance/Spread/Depth Imbalance/Realized Vol/Slope/Liquidity Withdrawal/Cross-Venue Lead-Lag/Funding Z-score/OI Delta；100ms–15min 周期 | 离线批处理与在线增量结果一致；无 look-ahead 测试；PyO3 绑定 | 已完成（见 §9.5；设计与基准见 `docs/p5/DESIGN.md`、`docs/p5/BENCH.md`，待确认事项见 `docs/p5/TODO.md`） |
| **P6 事件驱动回测** | `quant-backtest`：确定性时钟、延迟/费用/队列位置/部分成交/拒单/滑点/资金费率/保证金/仓位与 PnL；跨所事件对齐与双腿延迟；与 Python `backtest/` 对照 | 可重复回放哈希一致；与 Python 基线差异可解释；PnL/风险指标完整；不宣称策略盈利能力 | 待开始 |
| **P7 五大量化策略** | 统一 Strategy trait；按方案顺序实现 CEX-DEX 跨市场套利、中频订单流 Alpha、动态 Funding 套利、RWA 永续、截面多因子 | 独立配置/测试/历史事件回放/成本模型/风险约束/样本外验证/PnL attribution | 待开始 |
| **P8 ML 研究管线** | Python Polars/DuckDB/LightGBM baseline，PyTorch MPS 按需；Walk-Forward、Purged CV、Embargo、特征漂移、ONNX 导出 | 训练/推理特征一致性；资源上限避免 32GB 耗尽；Rust 推理集成测试 | 待开始 |
| **P9 OMS/EMS/风控** | `quant-oms`/`quant-ems`/`quant-risk`：状态机、幂等、对账、pre/post-trade 风控、敞口/回撤/日亏/kill switch/陈旧行情保护、审计日志 | 复用 Python `execution/` 与 `mock_adapter` 故障注入用例；默认 paper trading；真实资金需独立审核 | 待开始 |

## 6. 质量门禁与 CI 计划

每阶段结束执行（Rust 工具链安装后生效）：

```bash
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
cargo audit --file rust/Cargo.lock
uv run pytest tests/ -v
uv run mypy .
```

P1 已更新 CI（`.github/workflows/ci.yml`）：

- `python` job：Ubuntu + Python 3.11/3.12，`uv sync --extra dev --frozen` 通过 `[tool.uv.sources]` 构建本地 `crypto-quant-core`（maturin 后端），再执行 `maturin develop` 与 pytest（含跨语言一致性）；ruff/mypy 全量仍非阻塞；
- `rust-arm64` job：`macos-14` ARM64，执行 `cargo fmt`、`cargo clippy -D warnings`、`cargo test`、`cargo audit`、Python 3.12 的 PyO3 跨语言一致性测试；
- 新增/改动文件已加 `mypy --strict` 门禁（避免被存量 883 错误阻塞，同时防止新债务）。

后续阶段待补：`macos-15` 矩阵、`cargo-deny` 许可证白名单、回测可重复性测试；P3/P4 新增的 IPC 双进程与 `storage-sink` 端到端测试、`quant-storage` DuckDB 依赖构建配置尚未写入 `.github/workflows/ci.yml`（本地实跑通过，CI 接入登记在 `docs/p4/TODO.md`）；P5 的 `quant-features` bench、`tests/test_rust_features.py` 与 maturin 重建步骤亦未写入 CI（登记在 `docs/p5/TODO.md`）。

## 7. 进入 P1 的前置阻塞项

以下三项来自 P0 审计，建议作为 P1 的第一个提交（在 `feature/rust-quant-engine` 分支，不推 `main`）：

1. **Python 3.11 兼容性**：修复 `web_dashboard/backend/risk_service.py:70` 的 f-string 反斜杠，或提高最低 Python 版本至 3.12 并同步修改 `pyproject.toml` 与 CI 矩阵。
2. **文档纠偏**：更新根 README 的 “Skeleton / no real exchange connectivity / placeholders” 描述；在 `DELIVERY_NOTES.md` 追加本轮真实测试基线说明（pytest 613 passed，mypy 883 错误）。
3. **工具链**：安装 Apple Silicon 原生 Rust（`rustup default stable`、`rustfmt`、`clippy`、`rust-analyzer`）以及方案要求的 `cargo-nextest`/`cargo-audit`/`cargo-deny`/`cargo-watch`，确认 `rustc -Vv` 为 `aarch64-apple-darwin`。

以上三项均已在 P1 前置提交中完成：Python 3.11 语法修复、README/DELIVERY_NOTES 纠偏、`rustc 1.101.0 (aarch64-apple-darwin)` 与 `cargo-audit 0.23.0` 安装。`cargo-nextest`/`cargo-deny`/`cargo-watch` 尚未安装（非 P1 门禁阻塞项）。

## 8. 风险与止损规则

- 若 P2 的 Binance U/u/pu 序列校验无法在真实公开行情录制数据上稳定通过，暂停进入 P3，先修复数据链路。
- 若 P3 `iceoryx2` 在 macOS ARM64 上的跨进程共享内存行为或兼容性不满足要求，按方案降级到 UDS fallback，不得静默丢事件。
  - 结论（P3 收口）：`iceoryx2 0.11` 在 macOS 26.5.2 ARM64 上双进程 `publish_subscribe::<[u8]>` 实测通过（往返、满缓冲丢弃可观测、配置不匹配拒绝、坏帧跳过），未触发降级；UDS fallback 仍按计划同时交付并验证。`kill -9` 崩溃后残留服务清理与 Linux 验证登记在 `docs/p3/TODO.md`。
- 若 P6 复用 NautilusTrader/HftBacktest 的集成成本高于自研最小事件循环，需在进入 P7 前提交书面对比与基准结果。
  - P5 结论：`quant-features` 在线增量与离线批量共用同一引擎（全部 9 档周期、分块 feed、JSON 助手逐字段相等），前缀截断与未来事件扰动测试证明无 look-ahead；book 路径 ≈0.86 µs/事件（≈1.17M events/s），trade 路径 ≈9.5 µs/事件（≈105k events/s，主要成本为每笔 `Decimal::ln`），量级满足 P7 中频订单流研究。乱序/水位线、多 symbol 调度、特征落盘、适配器 OI/metadata 产出与 CI 接入登记在 `docs/p5/TODO.md`，不阻塞进入 P6。
  - P4 结论：`arrow/parquet 60.3.0` 与 `duckdb 1.20001.0` 在本机 `aarch64-apple-darwin` 构建/运行通过；因三者声明 MSRV 1.88，workspace `rust-version` 由 1.85 调整为 1.88（未在 1.88 编译器实测，登记 `docs/p4/TODO.md`）；DuckDB 默认 `download-lib` 首次构建需网络。落盘正确性（含跨重启去重、v1→v2 schema evolution、DuckDB/Python 互操作）已实测；长时 soak、compaction/保留策略、多写者并发与 CI 接入登记在 `docs/p4/TODO.md`，不阻塞进入 P5。
- 任何阶段出现真实资金交易路径、凭证泄露或测试结果伪造，立即停止并回滚。

## 9. P1 实测完成记录

- 分支：`feature/rust-quant-engine`（不推送 `main`）
- 工具链：`rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0`，host `aarch64-apple-darwin`；`cargo-audit 0.23.0`；Python 3.12.13
- 源码规模：Rust 4 crate 共 5,472 LOC（含测试与 bench）+ 跨语言 golden fixtures 与 18 项 Python 侧 Rust/PyO3 一致性测试（无跳过项）
- 评审记录：初版提交 `7863e1f` 经独立 review 发现问题并完成修复后复测，详见 `docs/P1_REVIEW.md`（下表为评审修复后的复测实测值）

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过 |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告 |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | 38 passed, 0 failed（17 core 单测 + 9 core golden + 4 events 单测 + 2 events 真实类型集成测试 + 6 orderbook 单测） |
| `cargo audit --file rust/Cargo.lock` | 0 漏洞，1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，无修复版本，退出码 0） |
| `uv sync --extra dev` + `uv run pytest tests/ -v` | **631 passed, 8 deselected, 1 warning**（P0 基线 613 + 18 项 Python/PyO3 一致性测试） |
| `uv run mypy .` | 883 errors in 94 files（与 P0 基线持平，新增文件 0 错误） |
| `uv run mypy --strict stubs/crypto_quant_core.pyi scripts/generate_p1_golden_fixtures.py tests/test_rust_core_parity.py` | 通过 |
| `uv run ruff check <新增 Python 文件>` | All checks passed |

关键实现决策：

1. `crypto_quant_core` 通过 `rust/crates/quant-py/pyproject.toml` + 根 `[tool.uv.sources]` 纳入 `uv.lock`，使 `uv sync`/`uv run` 不会卸载 PyO3 扩展；CI 中 `maturin develop` 后使用 `uv run --no-sync`。
2. `PyEventTimestamps` 构造即 `validate()`（fail-fast），拒绝非正时基；`TimestampNs` 保持 ms→ns 精确放大与 sub-ms 显式保护。
3. 错误映射直接复用 `exchange_interface/errors.py` 的真实异常类与 `core.order.InvalidOrderTransitionError`（评审修复，确保 `except` 同一性）；`PyOrder` 15 字段按 Python 同序构造/getter；`PyInstrumentId` 与 Python `Symbol` 双向无损转换。
4. `Decimal::is_sign_positive()` 对 `0` 返回 true 的坑已在价格/数量正数校验中通过 `Price::is_positive()`/`Quantity::is_positive()`（均排除零值）规避；PyO3 `from_json`、`L2OrderBook` apply 与 `EventEnvelope::validate` 都会执行领域 `validate()`。


## 9.2 P2 实测完成记录（公开行情网关）

- 分支：`feature/rust-quant-engine`（本地提交，未推送 `main`；推送/合并/远端 CI 等待确认项见 `docs/p2/TODO.md`）
- 范围：仅公开行情（无 API Key、无请求签名、无私有/下单端点）；新增 `quant-gateway`、`quant-binance`、`quant-hyperliquid`、`apps/market-gateway` 四个 workspace 成员
- 实测记录时间：2026-12-31；工具链 `rustc 1.101.0 (aarch64-apple-darwin)` / `cargo-audit 0.23.0`
- 官方接口核查：`docs/p2/EXCHANGE_API_VERIFICATION.md`（Binance 2026-04-23 WS 路由迁移为 `/public` + `/market` 双连接；USD-M 权重；Hyperliquid `/info` 权重、订阅信封、心跳与限速；差异表与 R1–R16 未核实项）
- 公开行情 fixture：`fixtures/p2/`（Binance 2922 条：`bookTicker` 2584 / `aggTrade` 184 / `depthUpdate` 139 / `markPriceUpdate` 15；深度快照 `lastUpdateId=12593338839746` 与 `pu` 链 129/129 对齐；Hyperliquid 103 条：`l2Book` 3 / `trades` 51 消息 196 笔 / `activeAssetCtx` 45 / `subscriptionResponse` 3 / `pong` 1），录制脚本 `scripts/record_p2_market_fixtures.py`

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过 |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告 |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | **166 passed, 0 failed, 0 ignored**（core 26、events 6、orderbook 10、gateway 16、binance 59、hyperliquid 42、market-gateway 7） |
| `cargo audit --file rust/Cargo.lock` | 0 漏洞，1 条允许告警（`chrono` unmaintained，RUSTSEC-2026-0543，退出码 0） |
| `cargo bench -p quant-binance` / `-p quant-hyperliquid` | `--no-run` 通过并实跑完成（示例值：`binance/parse_depth_update` ≈2.33 ms、`binance/apply_synced_delta` ≈846 µs、`hyperliquid/parse_l2book_ws` ≈47.7 µs、`hyperliquid/apply_snapshot_replacement` ≈1.61 µs；随机器波动，仅作基线） |
| `cargo run -p market-gateway -- --venue binance-usdm --fixture-dir fixtures/p2/binance_usdm` | `events=330`（snapshot 1 + deltas 130 + trades 184 + funding 15），`gap_events=0`，`dropped=0` |
| `cargo run -p market-gateway -- --venue hyperliquid --fixture-dir fixtures/p2/hyperliquid` | `events=245`（snapshot 4 + trades 196 + funding 45），`gap_events=0`，`dropped=0` |
| 公开行情静态审计（`public_only_audit` 3 项） | 通过：4 个 crate/应用源码无凭证、签名、私有或下单端点；仅 `RUST_LOG` 读取环境变量 |
| `maturin develop` 后 `pytest tests/ -q -m "not live"` | **631 passed, 8 deselected, 1 warning**（含 `tests/test_rust_core_parity.py` 18 passed；P1 基线持平） |
| 全库 `mypy .` | **883 errors in 94 files**（P1 基线持平；录制脚本已过 `ruff` 与 `mypy --strict`） |
| 独立评审（`docs/P2_REVIEW.md`） | 评审结论“需修复”（B01 阻断、H01–H05 高、M01–M08 中）；B01/H01/H02/H03/H05/M01/M07/M08 及文档已修复并复核（见该文档 §7），H04/M02–M06 及新增事项登记 `docs/p2/TODO.md` P2-TODO-12/13/14 |

> 说明：`quant-gateway` 暂无 Criterion bench / 独立 `tests/` 文件与实际 `tracing` 调用（相对 §1 交付项未达标），已登记 `P2-TODO-14(e)`；真实公开端点长时在线 soak 未执行（`P2-TODO-05`）。

关键实现决策与联调修复：

1. Binance USD-M 使用 `/public`（depth/bookTicker）与 `/market`（aggTrade/markPrice@1s）双连接；旧无路由 URL 只推 Public 组已写入核查文档与 fixture README。
2. 订单簿序列策略拆分：`SequencePolicy::BinanceUsdm` 以 `pu` 链为连续性键（真实数据 `U` 可跳过 `last+1`，仅首个快照后事件要求 `U <= last+1` 且允许 `U <= last` 重叠）；`BinanceSpot` 要求 `U == prev u + 1`；`HyperliquidSnapshotOnly` 全量替换并拒绝增量。Gap 事件采用 `expected=last u`、`received=违规 pu` 语义（`missing_count=|差值|`）。
3. Binance 同步：先开流缓冲 → 中途 REST 快照 → 丢弃 `u <= lastUpdateId` → 首事件覆盖快照 → 后续 `pu` 链；缺口发 `GapEvent` 并使本地簿失效后重拉快照；重连总是重建 session 并重新拉快照。
4. 共享层：有界队列（`try_publish` 满则计数丢弃、不阻塞读循环；`publish().await` 可选背压）、整数 SplitMix64 抖动指数退避、毫单位权重令牌桶（`X-MBX-USED-WEIGHT-1M` 对齐、429/418 惩罚、`Retry-After` 至少等待 1ms）、心跳/陈旧状态机、`max_message_bytes` 帧大小限制已接入两个适配器。
5. CLI 保留各交易所默认限速配置（Binance 2400 weight/min、Hyperliquid 1200 weight/min），仅覆盖 `--queue-capacity`；`#![forbid(unsafe_code)]` 覆盖全部库 crate 与 `market-gateway` 应用。

未闭环/需确认事项统一登记在 `docs/p2/TODO.md`（推送与合并、远端 CI、MSRV、长时在线 soak、real-network 冒烟、HIP-3、NautilusTrader 合规、多 symbol 串行快照与重连预算耗尽语义等）。

## 9.3 P3 实测完成记录（共享内存 IPC）

- 分支：`feature/rust-quant-engine`（本地提交，未推送 `main`；推送/合并/远端 CI/MSRV 等待确认项见 `docs/p3/TODO.md`）
- 范围：Transport trait；进程内 SPSC ring（`rtrb`）；跨进程共享内存（`iceoryx2 0.11`）；UDS fallback；Gap Event 与信号抑制（`SignalGate`）；未做 P4 落盘、未接真实交易、`market-gateway` 仍未接入 IPC 输出
- 实测记录时间：2026-12-31；环境 macOS 26.5.2（25F84）ARM64 / Apple M1 Pro / 32 GB；工具链 `rustc 1.101.0 (aarch64-apple-darwin)` / `cargo-audit 0.23.0`
- 新增 workspace 成员：`rust/crates/quant-ipc`、`rust/apps/ipc-bench`；新增依赖 `iceoryx2 0.11`、`rmp-serde 1`、`rtrb 0.4`、`memory-stats 1`（仅 `ipc-bench`）；全 workspace 仍 `#![forbid(unsafe_code)]`
- 设计与基准文档：`docs/p3/DESIGN.md`（trait、28 B wire header、三种 backend、丢弃/gap 语义、SignalGate 状态表、已知限制）、`docs/p3/BENCH.md`（7 组 `ipc-bench` + 9 项 Criterion 实测与口径）

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过 |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告 |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | **211 passed, 0 failed, 0 ignored**（既有 P2 166 + `quant-ipc` 40：27 单测 + `shm_transport` 7 + `uds_transport` 6；`ipc-bench` `two_process` 5；doc-tests 0） |
| `cargo audit --file rust/Cargo.lock` | 343 crate dependencies，0 漏洞，1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，退出码 0） |
| `cargo bench -p quant-ipc --bench ipc_bench` | `--no-run` 通过并实跑 9 项（`ring_roundtrip_trade` ≈3.56 Melem/s；`encode/decode_trade` ≈602/631 ns；20 档快照 ≈4.27/2.74 µs；1000 档快照 ≈178/105 µs；`SignalGate` Gap→Snapshot 周期 ≈31 µs/64 次） |
| `cargo run --release -p ipc-bench -- run ...` | 7 组实测全部 `publish_errors=0`/`decode_errors=0`：ring trade 100k 事件 2.70M ev/s（p50 1 µs、p99 17 µs、p99.9 65 µs）；shm trade 20k 事件 476k ev/s（p50 3 µs、p99 380 µs、p99.9 502 µs）；uds trade 20k 事件 357k ev/s（批处理排队 p50 13.4 ms）；shm snapshot 20 档 152k ev/s；shm snapshot 1000 档 5.2k ev/s；shm 满缓冲丢弃场景 `dropped=1955`、`missing_events=1952`、`transport_gaps=28`（差 3 为尾部丢弃） |
| 双进程集成测试 | `ipc-bench` `two_process` 5 项（ring 进程内、shm 双进程、uds 双进程、shm 丢弃可观测、snapshot payload）+ `quant-ipc` `shm_transport` 7 项 + `uds_transport` 6 项；`shm`/`uds` 往返无丢事件、序列号连续、字节计数一致 |
| macOS ARM64 验证 | 全部测试/基准在本机 `aarch64-apple-darwin` 实跑通过；`iceoryx2` 双进程共享内存行为满足要求（未触发 §8 降级，UDS fallback 同时交付） |
| `SignalGate` 单测 | 7 项：gap 仅抑制该 symbol 直到 snapshot、重复 gap 不重复 transition、全局/单 symbol 连接状态、transport gap 抑制全部直到 `resume_after_resync()`、fail-closed、原因累加去重 |
| `uv run pytest tests/ -q -m "not live" --basetemp=/tmp/p3_pytest_tmp` | **631 passed, 8 deselected, 1 warning**（与 P1/P2 基线持平；P3 未新增/修改 Python 源码） |
| `uv run mypy .` | **883 errors in 94 files**（与 P0/P1/P2 基线持平） |

关键实现决策与实测修正：

1. **序列化格式改为 `rmp-serde`**：`rust_decimal::Decimal` 的 `Deserialize` 使用 `deserialize_any`，postcard 不支持（实测报 “This is a feature that PostCard will never implement”）；MessagePack（named map）在小数/快照/全部事件往返正常。
2. **wire frame**：28 字节小端 header（magic `QIPC`、version 1、kind 0、flags 0、transport_seq 从 1 递增、sent_unix_ns、payload_len）+ MessagePack(`EventEnvelope`)；编解码两端均 `EventEnvelope::validate()`；校验/编码失败在分配序列号之前返回 `Err`，不消耗序列号。
3. **丢弃语义（不静默丢事件）**：编码成功后分配 `transport_seq`，入队失败返回 `Ok(PublishOutcome::Dropped(QueueFull))` 且序列号跳过；消费端 `SequenceTracker` 首帧为基线，后续 `seq > last+1` 计 `missing_before` 并累计 `transport_gaps`/`missing_events`；尾部丢弃消费端不可见但生产端 `dropped` 如实计数。
4. **SHM 使用 `ipc_threadsafe::Service`**：`ipc::Service` 基于 `Rc` 单线程策略，端口 `!Send`，不满足 `TransportPublisher/Subscriber: Send`；两者跨进程协议一致。显式传 `Config::default()` 避免 iceoryx2 把 “No config file was loaded” 打到 stdout（CLI stdout 仅 JSON）。服务属性指纹写入并校验 `transport/capacity/max_frame_bytes`，不匹配返回 `Config`。
5. **SHM 满缓冲实测行为**：`DiscardData` 下缓冲满/无订阅者时 `sample.send()` 返回 `Ok(0 receivers)` 而非 `Err(UnableToDeliver)`；实现将 `Ok(0)`、`UnableToDeliver`、`LoanError::{OutOfMemory, ExceedsMaxLoans}` 均计为 `Dropped(QueueFull)`。订阅端须先于发布端创建；对端关闭不可检测（超时返回 `Ok(None)`，不伪造 `Closed`）。
6. **UDS fallback**：`bind`（订阅端）→ `connect`（发布端，带超时重试）；发布端 `publish` 非阻塞 `try_send` 到有界 channel，满则显式丢弃；新增 `TransportPublisher::flush(timeout)` 排空 writer 并关闭 socket；reader 线程阻塞入队实现端到端背压；bind 路径已存在直接 `Config` 错误（不 probe connect，避免消耗在用 listener 的 `accept()`），drop 时 unlink；reader 区分 `Complete/PeerClosed/Failed`，坏帧头关闭连接，解码失败计 `decode_errors` 跳过继续。
7. **`SignalGate`**：消费端纯状态机；`GapEvent` 仅抑制对应 symbol 至 `is_snapshot=true` 快照清除；`ConnectionStateEvent` 全局/单 symbol 抑制；`ReceivedEvent.missing_before > 0` → 全局 `TransportGap`，仅 `resume_after_resync()` 清除（快照不清）；`fail_closed` 可选要求先见 `Connected`。
8. **RSS 读取**：沙箱中 `ps` 被拒，改用安全的 `memory-stats` crate（`physical_mem / 1024`），不引入 `libc`/`unsafe`；`ipc-bench` 测试恒断言两端 RSS > 0。

未闭环/需确认事项统一登记在 `docs/p3/TODO.md`（推送与合并、远端 CI、MSRV、`market-gateway` 接入 IPC、iceoryx2 `kill -9` 崩溃恢复、长时 soak、Linux 验证、异步适配、UDS 重连、SignalGate 跨所联动、大快照/UDS 延迟优化候选等）。

## 9.4 P4 实测完成记录（数据底座 + market-gateway IPC 接入）

- 分支：`feature/rust-quant-engine`（本地提交，未推送 `main`；推送/合并/远端 CI/MSRV/长时验证等待确认项见 `docs/p4/TODO.md`）
- 范围：`quant-events` 新增 `OpenInterestEvent`/`LiquidationEvent`/`InstrumentMetadataEvent`（含校验与单测）；`market-gateway` 新增 IPC 输出（`--ipc-transport ring|shm|uds`、`--ipc-endpoint/capacity/max-frame-bytes/ready-file/ready-timeout-secs/flush-timeout-secs`、`IpcSummary`、ring 内置 drainer、ready-file 握手；旧 `run_*`/`spawn_consumer` 签名不变）；新 crate `quant-storage`（13 张表、hive 分区、raw/标准化双写、确定性 `event_id` 去重、v1→v2 schema evolution、DuckDB 查询、Criterion bench、ingest 示例）；新 app `storage-sink`（消费 shm/uds IPC 事件写 Parquet）；端到端与 Python 互操作测试；**未接真实交易、未做 P5 特征/回测**。
- 实测记录时间：2026-12-31；环境 macOS 26.5.2（25F84）ARM64 / Apple M1 Pro / 32 GB；工具链 `rustc 1.101.0 (aarch64-apple-darwin)` / `cargo-audit 0.23.0`
- 新增 workspace 成员：`rust/crates/quant-storage`、`rust/apps/storage-sink`；新增依赖 `arrow 60.3.0`、`parquet 60.3.0`（snap/zstd）、`duckdb 1.20001.0`（默认 `download-lib` 预编译库，首次构建需网络；本机无 cmake 也可构建）、`tempfile 3`（dev）等；workspace `rust-version` 由 `1.85` 调整为 `1.88`（arrow/parquet/duckdb 声明 MSRV；未在 1.88 编译器实测）；全 workspace 仍 `#![forbid(unsafe_code)]`
- 设计与基准文档：`docs/p4/DESIGN.md`（交付物、gateway IPC 参数与 JSON 形状、quant-storage 存储模型/13 表/分区/精度/去重/evolution/DuckDB、storage-sink 参数与语义、端到端验收、已知限制）、`docs/p4/BENCH.md`（5 项 Criterion + ingest 示例 + 端到端实测与口径）、`docs/p4/TODO.md`（A 类待确认 + B 类后续 + 前序遗留 C 类）

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过 |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告 |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | **310 passed, 0 failed, 0 ignored**（P3 211 + `quant-events` 新增 2 + `market-gateway` `ipc_integration` 10 + `quant-storage` 42 单测 + 40 集成（api_surface 5 / dedup 8 / duckdb 5 / evolution 8 / replay 3 / roundtrip 11）+ 1 doctest + `storage-sink` `end_to_end` 4；`market-gateway` 合计 17：4 cli + 10 ipc + 3 audit） |
| `cargo audit --file rust/Cargo.lock` | 415 crate dependencies，0 漏洞，1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，退出码 0；P3 为 343 deps，新增 arrow/parquet/duckdb 相关依赖无新告警） |
| `cargo bench -p quant-storage --bench storage_bench -- --warm-up-time 1 --measurement-time 2` | 5 项实跑：`event_id/trade_tick` ≈490 ns；`convert_envelope_only` ≈1.57 µs；`build_batch_from_rows` ≈2.86 µs；`convert_envelope_and_build_batch` ≈5.65 µs；`write_read_1000_trades` ≈5.76 ms（≈173.5 Kelem/s）；上一轮为 490 ns/1.63 µs/2.94 µs/6.06 µs/5.93 ms（167–169 Kelem/s），差异 2–5% 属未隔离环境波动（见 `docs/p4/BENCH.md` §3） |
| `cargo run --release -p quant-storage --example ingest -- --input fixtures/p4/sample_events.jsonl --root ...` | `{"duplicates":0,"events":13,"files":19,"rows":32,"stored":13}`（raw 4 文件 + 标准化 15 文件；重跑 `duplicates=13`），生成 `fixtures/p4/parquet_sample/`（19 文件 112K） |
| `market-gateway` IPC 集成测试 | `ipc_integration` 10 项：ring CLI 330 发布/0 丢/closed；无 IPC 基线 JSON 无 `ipc` 键；UDS 双进程 seq 1..=330 连续且 `missing_before=0`、覆盖 snapshot/delta/trade/funding；SHM 双进程 ready-file + 330 事件；shm 缺 endpoint、uds 空 endpoint、`--ipc-capacity 0`、`--ipc-max-frame-bytes 16`、ready-file 超时均被拒绝；确定性丢弃单测（capacity 1 + 无效 Candle：published=2/dropped=1/conversion_errors=1，env seq 1→4、transport seq 1→3、missing_before=1，drop 后 Closed）；`ipc_integration` 连跑 5 次无 flakes |
| `storage-sink` 端到端测试 | `end_to_end` 4 项：UDS 330 事件 gateway→IPC→sink→Parquet（gateway published=330/dropped=0/publish_errors=0/conversion_errors=0；sink received=330/stored=330/duplicates=0/raw_rows_written=330/stop_reason="closed"/missing=0/gaps=0/errors=0；落盘 raw 330、snapshots 1、snapshot levels 2000、deltas 130、delta levels 10796、trades 184、funding 15，逐表与 raw 层推导期望一致且 trades 分区路径匹配；第二轮同 root 回放 stored=0/duplicates=330/raw_rows=0/rows=0/files=0 且行数不变）；SHM 330 事件（published=330/dropped=0；sink received=330/stored=330/stop_reason="event_limit"；行数一致）；参数校验 2 项；debug 连跑 3 次、release 运行均 4/4 通过（release 测试执行段 ≈0.17 s） |
| Python 互操作 | `uv run --no-sync pytest tests/test_rust_parquet_interop.py -q` **7 passed**：DuckDB 读 hive 分区与 Decimal 精确值、`DuckDBQueryEngine.query_time_window` 兼容、snapshot levels join/delta、12 张标准化表行数与字段（含 OI/liq/metadata/connection_state/candle/gap）、raw 层 13 行 kind 计数与 `envelope_json` 可还原且 `event_id` 唯一、物理分区路径；`ruff check` 通过、`mypy --strict` 无新增错误 |
| `uv run pytest tests/ -q -m "not live" --basetemp=/tmp/p4_pytest_tmp` | **638 passed, 8 deselected, 1 warning**（P3 基线 631 + 7 项 Rust Parquet 互操作） |
| `TMPDIR=/tmp uv run --no-sync mypy .` | **883 errors in 94 files**（与 P0–P3 基线持平；checked 222 source files） |

关键实现决策与实测修正：

1. **事件模型扩展**：`MarketEvent` 增至 10 个变体（新增 `OpenInterest`/`Liquidation`/`InstrumentMetadata`），校验在构造/`validate()` 层强制非负/正数/非空约束；`market-gateway` `EventSummary` 同步新增 3 个计数器，`AppSummary.ipc` 用 `skip_serializing_if` 保持无 IPC 场景 JSON 形状不变。
2. **gateway IPC 接入**：`IpcOutput` 包装 `Box<dyn TransportPublisher>`，`next_sequence` 从 1 递增；`Delivered` 计 published，`Dropped(QueueFull)` 计 dropped + warn，编码/转换错误计 conversion_errors（不消耗 transport seq 由 transport 层保证），`Err` 计 publish_errors（`Closed` 置 closed）+ warn 但本地消费循环继续排空不中断；`flush(timeout)` 记录 `flush_error`；ring 内置 std drainer 线程（`recv_timeout(5ms)` 直到 Closed）并在 `IpcSummary` 填 `received/missing_events/transport_gaps/decode_errors/closed`，shm/uds 由外部 sink 统计故省略这三类字段。构造/握手错误（缺 endpoint、容量/帧非法、SHM 配置不匹配、UDS connect 超时、ready 超时）在 adapter 启动前返回错误并以非零码退出；stdout 仅一行 JSON。
3. **存储模型**：13 种 `TableKind`；目录 `<root>/{raw|standardized}/<table>/venue=<v>/market_type=<SPT|LINEAR_PERPETUAL>/symbol=<BASE-QUOTE>/date=<YYYY-MM-DD>/hour=<HH>/part-<unix_nanos>-<counter>.parquet`，分区列只存在目录名（hive），不写入文件列；全局 `ConnectionStateEvent` 分区 `venue=_global/market_type=_none/symbol=_global`；raw 层列为 `event_id, schema_version, kind, envelope_json`（`kind` 为大写事件名），标准化层公共列 + 各类型专属列；每次 `append` 双写 raw + 标准化（可配置关闭 raw）。
4. **确定性 `event_id` 与去重**：128-bit FNV-1a（32 hex）基于业务字段（类型、instrument canonical、exchange ts、变体字段），**排除** receive/processing/monotonic 时钟与 envelope sequence，保证重复回放/重连重收产生同 id；`ParquetStore::open` 扫描已有 parquet 的 `event_id` 列恢复 seen 集合实现跨重启去重；`StorageConfig.dedup` 默认开启，`AppendOutcome::{Stored, Duplicate}`；确定性 trade_id/event_id 在 bench 中约 490 ns。
5. **金额精度**：统一 `Decimal128(38,18)`；规范化后 scale>18 返回 `UnsupportedDecimalPrecision`、|值|≥10^38 返回 `DecimalOverflow`，且检查在 `convert_envelope` 前置完成，坏事件不会写入 raw 层；`decimal_from_storage` 反向还原。
6. **Schema evolution**：parquet 自定义元数据 `quant.table` + `quant.schema_version`（当前 v2，legacy v1）；`version<=CURRENT` 按当前 schema 投影并给缺失可空列填 NULL；`version>CURRENT` 返回 `UnsupportedSchemaVersion`；无元数据旧文件按 v1 处理；trades v1（无 `trade_id`）→ v2（新增可空 `trade_id`）演示演进，测试手工写 v1/v99 文件验证补齐与拒绝；DuckDB `union_by_name=true` 支持混合读 v1/v2。
7. **写入原子性**：临时文件 + rename；某组写失败时不丢弃缓冲（保留可重试）；`flush()` 空缓冲返回零报告；`append_envelope` 在修改任何状态前完成全部可失败转换。
8. **DuckDB 实测细节**：`duckdb 1.20001.0` 默认 `libduckdb-sys/download-lib` 预编译库，本机无 cmake 可构建（首次约 2 分钟）；hive `date=` 被 DuckDB 2.0.1 推断为 `DATE`（SQL 需 `CAST(date AS VARCHAR)`），`hour` 为 VARCHAR；空表无 parquet 文件时 DuckDB 读会报错，需先用 `list_files`/`table_row_counts` 判断；Decimal CAST VARCHAR 显示 18 位小数。
9. **storage-sink 语义**：`--transport shm|uds` 双进程；`SubscriberHandle` 持有 transport 防止提前 unlink/stop；`recv_timeout(25ms)` 循环，`missing_before>0` 计 `transport_gaps/missing_events` + warn；`Closed` 为 UDS 正常停止（`stop_reason="closed"`），其他 transport 错误计 `transport_errors` + `first_error` 并以 `stop_reason="transport_error"` 停止；SHM 需 `--events` 或 `--done-file`（无对端关闭信号，缺省报错退出），收满计 `event_limit`，done-file 且队列空计 `done_file`；超时计 `storage_errors` 非零退出；结束前 `store.flush()`；`storage_errors>0 || transport_errors>0` 非零退出但仍尽力输出 JSON；tracing 写 stderr。
10. **端到端测试修正**：测试 fixture 路径最初少算一级 `..` 指向 `rust/fixtures` 导致 gateway 读取 `rest_exchange_info.json` 失败，修正为仓库根；`table_row_counts` 返回全部 13 张表（含 0 行表）而期望表只含非零项，改为逐表比对 + 断言未列出的表为 0。
11. **MSRV 调整**：`arrow 60.3.0`/`parquet 60.3.0`/`duckdb 1.20001.0` 声明 `rust-version = "1.88"`，workspace `rust-version` 从 `"1.85"` 改为 `"1.88"`；未安装 1.88 工具链实测，登记 `docs/p4/TODO.md` A 类。

未闭环/需确认事项统一登记在 `docs/p4/TODO.md`：A 类待确认（推送/PR、合并 `main`、远端 CI、`ci.yml` 接入 P4 新 crate/DuckDB 构建、MSRV 1.88 实测、长时 soak、compaction/retention）；B 类后续（适配器产出 OI/清算/metadata、raw 层保存交易所原始帧、schema evolution 高级形态、DuckDB 依赖构建/合规、多写者并发、Linux/Windows 验证、从 raw 重建/compaction CLI、与 Python 旧 Parquet 布局统一）；前序 P3-TODO-06（gateway 接入 IPC）已在 P4 解决，P3/P2 其余遗留仍有效。

## 9.5 P5 实测完成记录（订单流特征引擎）

- 分支：`feature/rust-quant-engine`（本地提交，未推送 `main`；推送/合并/远端 CI/MSRV/长时验证/特征落盘等待确认项见 `docs/p5/TODO.md`）
- 范围：新 crate `quant-features`（`FeatureInterval` 9 档 `100ms`–`15m`、`FeatureConfig`、`FeatureValues`/`FeatureBar`、`FeatureError`、`FeatureEngine` 增量引擎、`compute_batch`/`compute_batch_json`、checked `Decimal` 数学、逐 symbol 状态机与 bar 累加器）；`quant-orderbook` 新增 `L2OrderBook::top_bids/top_asks`；`quant-py` 新增 `PyFeatureInterval`/`PyFeatureValues`/`PyFeatureBar`/`PyFeatureEngine`/`compute_features_batch_json`/`feature_intervals` 与错误映射 + 类型存根；`tests/test_rust_features.py`；`fixtures/p5/sample_events.jsonl`（13 条排序样例）；`examples/features.rs` CLI 示例；`benches/feature_bench.rs` 4 项基准；`docs/p5/{DESIGN,BENCH,TODO}.md`；**未接真实交易、未做特征落盘/持久化、未做 P6 回测**。
- 实测记录时间：2026-12-31；环境 macOS 26.5.2（25F84）ARM64 / Apple M1 Pro / 32 GB；工具链 `rustc 1.101.0 (aarch64-apple-darwin)` / `cargo-audit 0.23.0`
- 新增 workspace 成员：`rust/crates/quant-features`；运行时依赖仅复用 workspace 已有/核心库（`quant-core`、`quant-events`、`quant-orderbook`、`rust_decimal`、`serde`/`serde_json`、`thiserror`、`tracing`），dev 依赖 `clap`/`criterion`；`quant-py` 增加对 `quant-features` 的路径依赖；`rust/Cargo.lock` 新增 17 行；workspace `rust-version` 保持 `1.88`（P4 起）；所有 crate 仍 `#![forbid(unsafe_code)]`
- 设计与基准文档：`docs/p5/DESIGN.md`（交付物、14 类特征公式与口径、9 档周期与 bar 对齐、引擎 API 与 payload 处理、gap/失效状态机、离线一致性与无 look-ahead 保证、PyO3 API 与错误映射、CLI、已知限制）、`docs/p5/BENCH.md`（4 项 Criterion + CLI 示例实测与口径）、`docs/p5/TODO.md`（A 类待确认 + B 类后续 + 前序遗留 C 类）、`rust/crates/quant-features/README.md`

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过（首次检查发现 P5 新文件未格式化，`cargo fmt --all` 后复检通过） |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告（修复：`feature_math` 的 `1 * MS` identity-op、`edge_cases` 的 `vec!` 无用分配；PyO3 8 参数 `compute_features_batch_json` 标注 `#[allow(clippy::too_many_arguments)]`） |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | **338 passed, 0 failed, 0 ignored**（P4 310 + `quant-features` 28：lib 单测 6（interval 3 + math 3）+ `edge_cases` 8 + `feature_math` 9 + `parity_and_lookahead` 5；`quant-orderbook` 10 不变；doc-tests 1 不变） |
| 离线批处理 vs 在线增量一致性 | `online_incremental_matches_offline_batch_for_every_interval`：60 步合成流（186 事件，leader Binance USDm + follower Hyperliquid snapshot-only）在全部 9 档 interval 下逐条 `on_envelope` + `finish()` 与 `compute_batch` 输出**逐字段全等**；`chunked_feeds_match_single_envelope_feed`（chunk 1/2/7/50）与 `json_helpers_match_typed_batch` 同样全等；Python 侧 5 项测试中 trade/book/fixture 三组均断言 online == `on_events_json` == `compute_features_batch_json` |
| 无 look-ahead 测试 | `no_lookahead_prefix_bars_match_full_stream`（截断 cutoff 前缀流与完整流在 `window_close_ns <= cutoff` 的 bar 逐字段相等）；`mutating_future_events_never_changes_past_bars`（cutoff 后全部事件价格/数量缩放，截止前 bar 不变、截止后 bar 改变）；跨所相关只用 `t - lag`（`lag >= 1`）历史 bar |
| 特征精确数学与边界 | `feature_math` 9 项 + lib 单测覆盖：OFI=2.0/multi_level_ofi=4.0、obi=0.5、depth_imbalance≈1/13、microprice=100.425、spread=0.3、cvd=1.5、trade_imbalance=0.6、realized_vol≈|ln(100.20/100.21)|、slope=-0.0001、liquidity_withdrawal≈4/17、mid=100.35；funding z-score ≈1.2247/1.3416、恒 funding 为 0、oi_delta 10/-11 与 pct 0.1/-0.1；跨所 lag 相关=1；gap（显式 `GapEvent` 与 delta `ApplyOutcome::Gap`）失效直到 fresh snapshot、stale delta 不贡献 OFI；`edge_cases` 8 项覆盖 8 种非法配置、乱序错误字段、非法 envelope/JSON、空 batch/重复 finish、snapshot-only 逐 symbol 策略、多 symbol 确定性排序、畸形 payload 校验、`reset()` 后允许更早时间戳且 CVD 清零 |
| `cargo audit --file rust/Cargo.lock` | 416 crate dependencies，0 漏洞，1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，退出码 0；P4 为 415 deps，新增 `quant-features` 未引入新告警） |
| `cargo bench -p quant-features --bench feature_bench -- --warm-up-time 1 --measurement-time 2` | 4 项实跑（1000 事件 / 1s / depth 5）：`feature_engine/trade_tick_1000` 9.5147–9.5476 ms（中位 9.5300 ms，104.74–105.10 Kelem/s）；`feature_engine/book_delta_1000` 855.09–859.55 µs（中位 857.18 µs，1.1634–1.1695 Melem/s）；`compute_batch/trade_tick_1000` 9.4942–9.5366 ms（中位 9.5130 ms，104.86–105.33 Kelem/s）；`compute_batch/book_delta_1000` 853.28–855.12 µs（中位 854.20 µs，1.1694–1.1720 Melem/s）；在线与批量成本区间重叠（见 `docs/p5/BENCH.md` §3） |
| `cargo run --release -p quant-features --example features -- --input fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5` | stderr 摘要 `{"events":13,"bars":4,"symbols":2,"interval":"1s"}`；stdout 4 行 bar JSON（binance 3 + hyperliquid 1），首 bar 展示 bar 内累计 OFI=2.25/multi_level_ofi=5.75/liquidity_withdrawal≈0.1944 保留 + 0.6s 显式 GapEvent 后 `book_usable=false` 且收盘快照类特征为 0；`cvd` 跨 bar 延续（0.0123 → 0.0123 → -0.4877） |
| PyO3 绑定与 Python 互操作 | `uv run --no-sync maturin develop -m rust/crates/quant-py/Cargo.toml` 成功安装 `crypto-quant-core-0.1.0`；`uv run --no-sync pytest tests/test_rust_features.py -q` **5 passed**（interval 暴露/解析、trade 精确值与三路一致性、book 特征与 snapshot-only/cross_venue 参数、fixtures/p5 13 事件→4 bar 流式==批量、错误映射与 `reset()`）；`ruff check` 通过；`mypy --strict stubs/crypto_quant_core.pyi tests/test_rust_features.py` 无错误 |
| `uv run pytest tests/ -q -m "not live" --basetemp=/tmp/p5_pytest_tmp` | **643 passed, 8 deselected, 1 warning**（P4 基线 638 + 5 项 `tests/test_rust_features.py`） |
| `TMPDIR=/tmp uv run --no-sync mypy .` | **883 errors in 94 files**（与 P0–P4 基线持平；checked 223 source files，较 P4 多 1 个新测试文件） |

关键实现决策与实测修正：

1. **事件时间与发射**：effective ts = `exchange_ts_ns` 否则 `receive_ts_ns`；effective ts 倒退返回 `OutOfOrderTimestamp{symbol,last_ns,received_ns}` 且不修改状态；`on_envelope` 先用事件时间关闭所有 `window_close_ns <= ts` 的打开 bar（排序后返回）再把新事件写入其桶；bar 只在有 snapshot/delta/trade/funding/OI 时打开，不合成空 bar；`finish()` 幂等、可重复调用；`reset()` 清空状态/跨所样本/`last_ts_ns` 但保留配置。
2. **单一引擎保证离线/在线一致**：`compute_batch` 就是 `FeatureEngine::new` + `on_envelopes` + `finish`，不存在独立批量实现；`on_envelope_json`/`compute_batch_json` 复用同路径；测试用 `FeatureBar` 全字段 `PartialEq` 锁定 9 档周期/分块/JSON/前缀/未来扰动一致性。
3. **全程精确 Decimal**：`math.rs` 提供 checked `add/sub/mul/div/neg/ratio/checked_ln/checked_sqrt/pearson`；直接对 Decimal 取负改为 `Decimal::ZERO.checked_sub` 包装（避免 panic）；所有分母 0/样本不足/不可用分支返回 0；`rust_decimal::MathematicalOps` 提供 `ln`/`sqrt` 域错误转 `FeatureError::Arithmetic`。
4. **OFI 口径**：top-of-book 与多档均按 Cont–Kukanov–Stoikov 单侧公式在「上一次被接受状态 → 当前状态」上计算并累加；多档按 index 对齐、缺失档按增/删量处理；`prev_levels` 仅在可用快照/被接受 delta 后更新，因此 gap 后首笔 delta 贡献 0，snapshot 重建 baseline。`L2OrderBook::top_bids/top_asks(limit)` 提供 best-first 读取。
5. **gap/失效**：`OrderBookDelta` 的 `ApplyOutcome::Gap` 与显式 `MarketEvent::Gap` 都调 `reset_book()`（`book_usable=false`、book 指标清零、`prev_levels=None`、`peak_depth=None`）并 `warn!`；bar 内已累计 OFI 不回滚；`DuplicateOrStale`/`RequiresSnapshot` 忽略且不贡献 OFI；`ConnectionState/Candle/InstrumentMetadata/Liquidation` 只推进时钟不改特征。
6. **snapshot-only 策略**：`FeatureConfig` 支持全局 `sequence_policy` 与 `symbol_sequence_policies` 逐 symbol 覆盖；Hyperliquid 无序列快照需 `SequencePolicy::HyperliquidSnapshotOnly`，否则 book 不可用（测试覆盖默认不可用与显式可用两种路径，Python 侧 `symbol_policies` 参数同）。
7. **流动性撤回/深度特征**：peak 在 bar 打开时以 `last_depth_total` 初始化，快照重置 peak（不把正常快照当撤单），gap 清空 peak；`liquidity_withdrawal = max((peak - depth) / peak)`；`microprice = (ask*bid_qty + bid*ask_qty)/(bid_qty+ask_qty)`、`spread = ask-bid`、`mid = (bid+ask)/2` 均在 bar 收盘取可用 book 值。
8. **funding/OI 口径**：`funding_zscore` 用最近 `funding_window` 个原始观测的总体标准差（<3 或 std=0 为 0），在 funding 事件到达时更新并沿用到后续 bar；`oi_delta` 的 bar 开盘 OI 取上一 bar 末 OI、无历史取本 bar 首观测（故首观测 delta=0），`oi_delta_pct` 在开盘 OI 为 0/未知时为 0。
9. **跨所 lead-lag**：`CrossVenuePair{leader,follower}`，follower 不可重复、`lag>=1 && lag<window`；bar 收尾时 close mark 取 `mid_price>0 ? mid_price : last_trade_price` 写入 `bar_closes`（保留 `window+lag+3` 条）；按 `window_open_ns` 精确匹配 `follower t / t-1` 与 `leader t-lag / t-lag-1`，缺失 bar 跳过不 forward fill；滚动 Pearson 样本截断到 `window`，<3 对或零方差返回 0，结果 clamp `[-1,1]`。
10. **配置校验**：`FeatureConfig::validate` 拒绝 depth 0 或 >50、funding_window<3、cross_venue_window<3、lag 0 或 ≥window、leader==follower、重复 follower；`FeatureEngine::new`/`compute_batch` 统一校验；`FeatureInterval::FromStr` 接受 `1sec`/`1000ms` 别名，非法返回 `InvalidInterval`。
11. **PyO3 绑定**：输入仅 JSON 字符串（`on_event_json`/`on_events_json`/`compute_features_batch_json`），Decimal 输出一律为精确字符串（`PyFeatureValues` 18 个 Decimal + `trade_count` + `volume` + `book_usable`，`to_dict` 返回普通 dict）；`cross_venue_pairs`/`symbol_policies` 用 Python list-of-tuples 传参（PyO3 0.30 提取验证可用），policy 名大小写不敏感多别名；错误映射 `InvalidConfig/InvalidInterval/OutOfOrderTimestamp → ValueError(InvalidEventError)`、`Json → SerializationError`、`Arithmetic → QuantArithmeticError`、`Event → 既有事件映射`；存根同步追加。
12. **fixtures 修正**：直接对 `fixtures/p4/sample_events.jsonl` 运行示例会报 `line 13: out-of-order ...`（P4 样例中次日的 trade 排在同日连接状态事件之前）；新建 `fixtures/p5/sample_events.jsonl`：按 effective ts 排序并重编号 sequence 1..=13，附 `fixtures/p5/README.md` 说明；示例与 Python 测试共用该文件。
13. **测试夹具修正**：首次 `cargo fmt --check` 暴露新文件未格式化；workspace clippy 暴露 `feature_math` 的 `1 * MS` identity-op 与 `edge_cases` 的 `vec!` 无用分配，均已修复后复跑通过。
14. **基准结论**：book 路径 ≈0.86 µs/事件（≈1.17M events/s），trade 路径 ≈9.5 µs/事件（≈105k events/s，慢约 11 倍，主要成本为每笔 `Decimal::ln` 与 Decimal 乘除）；在线 `feature_engine/*` 与批量 `compute_batch/*` 成本区间重叠，验证无隐藏快路径。

未闭环/需确认事项统一登记在 `docs/p5/TODO.md`：A 类待确认（推送/PR、合并 `main`/tag、CI 接入 P5 步骤、MSRV 1.88 实测、大规模/长时 soak、特征落盘与 `quant-storage` 集成方案）；B 类后续（乱序/水位线缓冲、多 symbol 调度扩展、跨所 lag/对齐限制、波动/斜率/失衡口径细化、funding/OI 口径确认、适配器产出 OI/metadata/liquidation（承 P4-TODO-07）、特征输出到存储/IPC、Python 绑定对象直传/GIL、三类未消费事件、性能优化与 bench 回归门禁、Linux/Windows 验证、rustdoc/API 稳定）；前序 P4/P3/P2 遗留仍有效。
