# Rust Migration Plan — crypto_quant_framework (P0)

> 本文件是 Phase 0 交付的迁移规划，基于 `c282d335ad82968293d2a4a1c90088645ea9cf58` 的实测审计结果。
> 方案原则：**渐进式替换、双语言兼容、禁止推倒重写、默认仅公开行情/历史回放/模拟交易**。
> 当前状态：**P0 已完成；P1、P2 已在 `feature/rust-quant-engine` 分支完成并通过全套质量门禁（实测记录见 §9）**。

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
| **P3 共享内存 IPC** | Transport trait；进程内 SPSC ring；跨进程共享内存；UDS fallback；Gap Event 与信号抑制 | 双进程集成测试；Criterion 真实吞吐/P50/P95/P99/P99.9/内存/丢事件报告；macOS ARM64 验证 | 待开始 |
| **P4 数据底座** | Arrow/Parquet 标准化落盘与 schema evolution；原始/标准化分离；DuckDB 查询；venue/market_type/symbol/date/hour 分区 | 完整性、去重、回放一致性与 DuckDB 查询测试；至少覆盖 snapshot/delta/trade/funding/OI/liq/metadata/connection_state | 待开始 |
| **P5 订单流特征** | `quant-features` 增量 OFI/Multi-Level OFI/OBI/Microprice/CVD/Trade Imbalance/Spread/Depth Imbalance/Realized Vol/Slope/Liquidity Withdrawal/Cross-Venue Lead-Lag/Funding Z-score/OI Delta；100ms–15min 周期 | 离线批处理与在线增量结果一致；无 look-ahead 测试；PyO3 绑定 | 待开始 |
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

后续阶段待补：`macos-15` 矩阵、交易所行情解析 fixture 测试、IPC 跨进程测试、回测可重复性测试、`cargo-deny` 许可证白名单。

## 7. 进入 P1 的前置阻塞项

以下三项来自 P0 审计，建议作为 P1 的第一个提交（在 `feature/rust-quant-engine` 分支，不推 `main`）：

1. **Python 3.11 兼容性**：修复 `web_dashboard/backend/risk_service.py:70` 的 f-string 反斜杠，或提高最低 Python 版本至 3.12 并同步修改 `pyproject.toml` 与 CI 矩阵。
2. **文档纠偏**：更新根 README 的 “Skeleton / no real exchange connectivity / placeholders” 描述；在 `DELIVERY_NOTES.md` 追加本轮真实测试基线说明（pytest 613 passed，mypy 883 错误）。
3. **工具链**：安装 Apple Silicon 原生 Rust（`rustup default stable`、`rustfmt`、`clippy`、`rust-analyzer`）以及方案要求的 `cargo-nextest`/`cargo-audit`/`cargo-deny`/`cargo-watch`，确认 `rustc -Vv` 为 `aarch64-apple-darwin`。

以上三项均已在 P1 前置提交中完成：Python 3.11 语法修复、README/DELIVERY_NOTES 纠偏、`rustc 1.101.0 (aarch64-apple-darwin)` 与 `cargo-audit 0.23.0` 安装。`cargo-nextest`/`cargo-deny`/`cargo-watch` 尚未安装（非 P1 门禁阻塞项）。

## 8. 风险与止损规则

- 若 P2 的 Binance U/u/pu 序列校验无法在真实公开行情录制数据上稳定通过，暂停进入 P3，先修复数据链路。
- 若 P3 `iceoryx2` 在 macOS ARM64 上的跨进程共享内存行为或兼容性不满足要求，按方案降级到 UDS fallback，不得静默丢事件。
- 若 P6 复用 NautilusTrader/HftBacktest 的集成成本高于自研最小事件循环，需在进入 P7 前提交书面对比与基准结果。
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
