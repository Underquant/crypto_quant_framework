# Architecture Audit — crypto_quant_framework (P0)

> 本文件是 Rust 渐进式重构方案 Phase 0（代码审计）的交付物。
> **P0 不修改任何业务代码**；仅新增本目录下的审计文档与真实检查日志。

## 1. 审计基线与运行环境

| 项目 | 实测值 |
| --- | --- |
| 仓库 | `Underquant/crypto_quant_framework` |
| 当前 Git commit | `c282d335ad82968293d2a4a1c90088645ea9cf58` |
| Commit 时间 | `2026-12-31T07:06:22+08:00` |
| Commit 说明 | `Initial commit: crypto quant framework with adapters, strategies and tests` |
| 分支 / 远端 | `main` / `git@github.com:Underquant/crypto_quant_framework.git` |
| 工作区状态 | 审计开始时干净（无未提交修改） |
| 操作系统 | macOS 26.5.2, `arm64` |
| 内存 | 32.0 GB |
| Python | 系统 `3.13.12`；`uv` 测试环境 `3.12.13`（`pyproject.toml` 要求 `>=3.11`） |
| uv | `0.11.3 (aarch64-apple-darwin)` |
| Rust 工具链 | **未安装**：`cargo`、`rustc`、`rustup` 均不在 PATH |

基线固定命令与锁定依赖：`uv sync --extra dev --frozen` 成功，未修改 `uv.lock`。

## 2. 测试与静态检查真实结果

所有输出均保存于 `docs/p0/`，无补写、无推测。

### 2.1 Python 测试基线

命令：`uv run pytest tests/ -v`

- 退出码：`0`
- 结果：**613 passed, 8 deselected, 1 warning in 3.18s**
- 默认 `addopts = -ra --strict-markers -m "not live"` 排除了 8 个外网测试（Binance 3、Bybit 3、Hyperliquid 2）。这 8 个测试已通过 `--collect-only` 确认存在，未在本轮执行，因此**不构成网络连通性证明**。
- 覆盖率（附加命令 `uv run pytest -q -m "not live" --cov=. --cov-report=term-missing:skip-covered`）：**TOTAL 15741 statements, 3220 missed, 80%**。
- 告警：`fastapi/testclient.py` 的 `StarletteDeprecationWarning`（`httpx` + `starlette.testclient` 弃用），以及 pytest-asyncio 的 `asyncio_default_fixture_loop_scope` 未设置提示。
- 原始日志：`docs/p0/pytest_baseline.log`（635 行）。

**重要修正**：`DELIVERY_NOTES.md` §3f 及各子包 README 中“pytest 从未真正执行”的历史声明，在本机真实环境中**已失效**；本轮已实际执行并通过 613 个离线测试。历史关于交易所实盘/测试网、Docker 构建、Hyperliquid 签名字节级兼容的未验证声明仍然有效。

### 2.2 类型检查基线

命令：`uv run mypy .`（`pyproject.toml` 中 `strict = true`）

- 退出码：`1`
- 结果：**Found 883 errors in 94 files (checked 217 source files)**

按模块分布：

| 模块 | 错误数 |
| --- | ---: |
| `tests/` | 497 |
| `web_dashboard/` | 119 |
| `execution/` | 114 |
| `exchange_interface/` | 61 |
| `portfolio_optimization/` | 22 |
| `risk/` | 15 |
| `adapters/` | 12 |
| `strategy/` | 10 |
| `observability/` | 10 |
| `storage/` | 8 |
| `scripts/` | 7 |
| `backtest/` | 6 |
| `notifications/` | 2 |

按错误码（前 8 项）：`no-untyped-def` 388、`type-arg` 199、`no-untyped-call` 100、`arg-type` 65、`operator` 27、`no-any-return` 21、`attr-defined` 17、`index` 17。

原始日志：`docs/p0/mypy_baseline.log`（991 行）。CI 中 mypy 当前是 `continue-on-error: true`（非阻塞），因此这一基线长期未被强制。

### 2.3 Lint 基线

命令：`uv run ruff check . --statistics` / `--output-format concise`

- 共 **1051** 项，其中 **964** 项可自动修复；最主要的是 `FURB157 verbose-decimal-constructor` 766 项。
- **12 项 `invalid-syntax`**：全部位于 `web_dashboard/backend/risk_service.py:70`，原因是 f-string 中使用反斜杠转义（Python 3.12 才允许）。这与 `pyproject.toml` 声明的 `requires-python = ">=3.11"` 及 CI 的 Python 3.11 矩阵冲突，3.11 下该文件无法解析。
- 原始日志：`docs/p0/ruff_statistics.txt`、`docs/p0/ruff_concise.txt`。

## 3. README 与实际代码一致性核对

| 文档声明 | 实际状态 | 影响 |
| --- | --- | --- |
| 根 README 标题与开头称 “Skeleton”，“contains no real exchange connectivity”，`risk/strategy/execution` 是 placeholders | 已存在 Binance/Bybit/Hyperliquid 三套适配器（35 个 `.py`）；`execution/` 有完整 `SqliteOrderExecutor`、`Reconciler`、auto_trader；`risk/general_risk_gate.py`、`strategy/` 多个具体策略已实现 | 根 README 前半部分严重过时，且与其后半部分（全自动交易、看板说明）自相矛盾 |
| README §2 Quick start 推荐 `uv sync --extra dev && uv run pytest tests/ -v && uv run mypy .` | pytest 613 通过；`mypy .` 883 错误 | 照文档执行 mypy 会失败，但 CI 将其设为非阻塞 |
| README §1 列出 `storage/parquet_store.py`、`core/precision.py` 等 | 均存在 | 一致 |
| README §5 “mypy 必须对新代码无错误” | 全仓库 strict 模式 883 错误 | 新代码门槛与存量现实脱节；P1 需要明确“新增文件零错误 + 存量不回退”策略 |
| `DELIVERY_NOTES.md` §1 称 `risk/strategy` 仍是接口占位、`DELIVERY_NOTES.md` §3f 称 pytest 从未执行 | `risk/general_risk_gate.py` 与具体策略已实现；pytest 已真实执行通过 | 交付说明混合了不同阶段的快照，需按当前提交重新校准 |
| `pyproject.toml` 声明 Python `>=3.11`，CI 覆盖 3.11/3.12 | `web_dashboard/backend/risk_service.py:70` 使用 3.12 专属语法 | Python 3.11 环境会直接语法错误；应在 P1 前修复或提高最低版本并同步 CI |

## 4. 模块真实实现度盘点

代码量口径：仅统计 `.py` 文件总行数；`NotImplementedError` 多数来自抽象基类，不等同于占位模块。

| 模块 | 文件数 / LOC | 真实实现状态 | 关键证据 |
| --- | ---: | --- | --- |
| `core/` | 10 / 607 | **真实实现** | `Symbol`、`MarketType(SPOT/LINEAR_PERPETUAL)`、`Timestamp(epoch_ms)`、`PrecisionRule/Spec`（Decimal step）、`ContractSpec/PerpetualDetails`、`Order` 合法状态机、`Candle/Tick/OrderBookSnapshot/FundingEvent`、`Position`、`Balance`、`Trade` |
| `exchange_interface/` | 16 / 2143 | **抽象契约 + 两个真实实现** | `MarketDataInterface`/`TradingInterface`/`AuthStrategy` 为 ABC（12+9 处 `raise NotImplementedError` 属正常抽象）；`mock_adapter` 含故障注入；`paper_adapter` 含本地模拟账户与公开行情；`registry.py` 工厂；`common/backoff.py` 共享退避 |
| `adapters/` | 35 / 5717 | **真实实现（未经过真实网络订单生命周期）** | Binance 现货+U 本位永续、Bybit V5 现货+线性永续、Hyperliquid 现货+永续；认证、错误映射、REST/WS、symbol 映射；详见 `DELIVERY_NOTES.md` §3a–e 风险 |
| `storage/` | 7 / 649 | **真实实现，能力有界** | `ParquetMarketDataStore`（partition + 有界异步写 + backpressure `block`/`drop`）、`DuckDBQueryEngine`、SQLAlchemy SQLite 模型、Alembic 迁移；但主要存储 OHLCV/ticks，未提供 L2 增量/资金费率/OI/清算的完整写库与回补链路 |
| `backtest/` | 6 / 1197 | **真实实现（逐 K 线级别）** | `HistoricalCandleReplay`、`merge_chronological`、`FeeSchedule`/滑点/资金费率、`BacktestEngine`、指标；无盘口深度、无部分成交、无队列位置、无逐笔延迟；`backtest/README.md` 已诚实披露 |
| `execution/` | 13 / 3708 | **真实实现** | `SqliteOrderExecutor`（确定性幂等键、查询后重试、部分成交、撤单竞态）、`Reconciler`、`kill_switch`、`auto_trader`、`reconciliation_service`、`target_position` |
| `risk/` | 4 / 1198 | **真实实现 + ABC** | `DashboardRiskGate`、`GeneralRiskGate`（10 条可插拔规则）；`risk/interfaces.py` 抽象检查类；`MarginRatioRule` 因无真实保证金率数据源默认保守拒绝 |
| `strategy/` | 12 / 2679 | **真实实现（参考策略）** | `Strategy` ABC + `TargetWeightStrategy`、EMA 交叉、RSI/BOLL、动量轮动、CAPM/三因子等；`interfaces.py` 的 4 处 `NotImplementedError` 为基类 |
| `portfolio_optimization/` | 17 / 2498 | **真实实现** | 风险平价、最小方差、目标收益、最大夏普、Black-Litterman、约束投影、协方差收缩；`scipy` 为可选后端，未安装时 numpy 回退 |
| `observability/` | 3 / 664 | **真实实现** | `LatencyTracker`/`StopWatch` 阶段计时，`diagnostics.py` 提供实测诊断脚本；`REALTIME_ANALYSIS.md` 含实测与代理指标区分 |
| `notifications/` | 10 / 795 | **真实实现** | Webhook/飞书/钉钉/Telegram 通道、HMAC 签名、URL 脱敏、异步分发器 |
| `web_dashboard/` | 17 / 3337 | **真实实现** | FastAPI + 单页 UI，鉴权、预览→确认一次性 token、审计日志、调参、再平衡、 killer switch、全自动交易状态；`market_service.py` 覆盖率仅 20% |
| `tests/` | 65 / 9537 | **真实有效** | 613 离线用例通过，含 7 目标适配器一致性套件与属性测试 |

### 4.1 已确认的“占位/不可依赖”项（非代码空壳，而是数据或协议占位）

1. 三家永续适配器的 `maintenance_margin_rate` / `liquidation_fee_rate` / Binance `max_leverage=125` 均为固定常量，不是交易所分档真实值（`DELIVERY_NOTES.md` §3e）。
2. `execution/storage.py` 合成 `Trade.fee=0`：`Order` 模型无手续费字段，不能用于真实 PnL。
3. `adapters/hyperliquid/crypto_minimal.py` 手写 Keccak-256/secp256k1/RFC6979，用规范 JSON 替代 msgpack 做 action hash；未与官方签名字节级比对，**禁止连接真实账户**（`DELIVERY_NOTES.md` §3b）。
4. `TradingInterface` 无“历史成交明细”方法，对账只能做订单状态级核对。
5. Binance / Bybit / Hyperliquid 订单状态映射来自文档推导，未经真实订单生命周期验证（§3c）。
6. Bybit 仅支持 one-way 模式（`positionIdx=0`），不支持 hedge 模式（§3d）。
7. 行情侧均为快照/部分深度：`OrderBookSnapshot.is_snapshot=True`、`sequence=lastUpdateId`，**没有** Binance U/u/pu 序列校验、缺口检测、快照恢复，也没有 L2 delta 重放与业务级 Gap Event。

## 5. 核心数据模型与接口现状（面向 P1 兼容）

| 方案 P1 目标类型 | 当前 Python 对应 | 差距与兼容策略 |
| --- | --- | --- |
| `InstrumentId` / `VenueId` | `core.symbol.Symbol(exchange, base, quote, market_type, native_symbol)`，`canonical = "exchange:BASE/QUOTE:TYPE"` | Python 将 venue 存在 `Symbol.exchange` 字符串；Rust 可引入强类型 `VenueId`/`InstrumentId`，PyO3 提供与 `Symbol` 的双向转换 |
| `MarketType` | `SPOT` / `LINEAR_PERPETUAL` | 可直接映射；后续 RWA/HIP-3 需扩展而不破坏现有枚举值 |
| `ContractSpec` | `core.contract.ContractSpec` + `PerpetualDetails` + `FundingSchedule` + `PrecisionSpec` | 结构可对齐，但保证金率/清算费率为占位常量，Rust 侧不宜当作真实风控参数 |
| `Price` / `Quantity` / `Money` | `Decimal`（`core.precision` 使用 step-size `Decimal`） | 禁止 float；Rust 用 `rust_decimal` 或定点 `i128` + scale/tick，边界转 `Decimal` |
| `Timestamp`（UTC ns + 多时基） | `Timestamp(epoch_ms: int)`，仅毫秒 | **关键差距**：`core/timestamp.py` 文档称“内部 timezone-aware UTC datetime”，实际只存 epoch_ms。不能把 ms×1e6 当真实 ns；P1 在 Rust 保留 `exchange_ts_ns`/`receive_ts_ns`/`processing_ts_ns` + monotonic，Python 边界显式降级为 ms |
| `MarketEvent` / `OrderBookDelta` / `TradeTick` | 仅有 `Candle`、`Tick`、`OrderBookSnapshot`、`FundingEvent`；`OrderBookSnapshot.is_snapshot=False` 可表达差量但无标准 delta 语义 | P1 在 Rust 新增不可变事件枚举，Python 侧保持老模型，用 PyO3 适配器桥接 |
| 订单模型 | `Order` + `OrderStatus` 状态机（6 状态，合法转移 enforced） | Rust OMS（P9）应复用同一状态机语义与非法转移异常映射 |

## 6. 模块依赖关系与架构风险

基于 AST 导入分析的真实内部依赖：

```
core                  -> (无内部依赖)
notifications         -> (无内部依赖)
portfolio_optimization-> (无内部依赖)
risk                  -> core
storage               -> core, observability
observability         -> core, execution(延迟导入)
strategy              -> core, portfolio_optimization, risk
adapters              -> core, exchange_interface
exchange_interface    -> core, observability, adapters(延迟导入: registry / paper price_source)
execution             -> core, exchange_interface, notifications, observability, risk, strategy, web_dashboard(延迟导入)
backtest              -> core, execution, risk, storage, strategy
web_dashboard         -> core, exchange_interface, execution, risk, strategy
```

观察到的分层问题：

1. **抽象层反向依赖具体实现**：`exchange_interface/registry.py` 与 `paper_adapter/price_source.py` 延迟导入 `adapters.*`。这是有意的工厂模式，但意味着 `exchange_interface` 不能独立打包；Rust 侧应把 trait 与注册表分开，避免循环依赖。
2. **执行层依赖展示层**：`execution/auto_trader.py` 延迟导入 `web_dashboard.backend.strategy_registry` 读取策略配置；策略加载与 SQLite 配置耦合。Rust 引擎不应继承这一耦合，应通过配置/接口注入。
3. **观测层反向依赖执行层**：`observability/diagnostics.py` 延迟导入 `execution.storage` / `execution.risk_gate`；属于诊断脚本，不是核心运行时依赖，但会污染分层。
4. **回测依赖执行层工具**：`backtest/engine.py` 导入 `execution.target_position.target_position_to_intent`，用于共享意图转换。这是当前“同一策略跑回测与实盘”的关键粘合点，Rust 迁移时应抽取到共享 `quant-core`。

外部依赖无版本冲突；所有适配器复用 `aiohttp` / `httpx` / `websockets`，未引入交易所 SDK（详见 `DEPENDENCY_REVIEW.md`）。

## 7. 保留 / 重构 / 替换决策

### 保留并作为 Python 控制层与研究层

- `core/` 公共数据模型与 `Order` 状态机（保持 API 与现有 613 个测试通过）
- `exchange_interface/` 抽象契约、`mock_adapter`、`paper_adapter`
- `storage/` Parquet/DuckDB/SQLite 与 Alembic 迁移
- `strategy/`、`portfolio_optimization/`、`web_dashboard/`、`notifications/`、`observability/`
- `backtest/` Python 版本作为 Rust 事件驱动回测的对照基线

### 优先替换为 Rust 实现（按方案阶段）

- P1：`core` 热路径类型与事件（`quant-core` / `quant-events` / `quant-orderbook` / `quant-py`）
- P2：行情网关（当前 Python 适配器缺序列校验、缺口恢复、有界队列）
- P3：共享内存 IPC（当前进程内回调，无跨进程传输）
- P4：标准化行情落盘（当前 `storage/` 以 OHLCV 为主，无完整 L2/funding/OI/liq 回补）
- P5：增量订单流特征（当前 `strategy/indicators.py` 是批处理指标，无在线 OFI/OBI/Microprice）
- P6：事件驱动回测（当前 `backtest/` 仅逐 K 线，无 L2 replay、队列位置、双腿延迟）
- P9：OMS/EMS/实时风控（复用 Python 状态机与故障注入语义，逐步替换热路径；保留现有 SQLite 账本直至兼容验证完成）

### 不推荐整体替换

- 不直接引入 NautilusTrader 替代全部 Python/策略层；先以 LGPL 合规审查 + 局部能力评估为前提。
- 不同时引入 NautilusTrader 与 HftBacktest 做重复功能；在 P6 用明确 spike 决定复用边界（见 `DEPENDENCY_REVIEW.md`）。

## 8. 技术债务与风险清单（按阻塞程度排序）

| 优先级 | 问题 | 证据 | 建议处理时机 |
| --- | --- | --- | --- |
| 高 | `mypy .` 883 错误，strict 模式未真正生效 | `docs/p0/mypy_baseline.log` | P1 起对新增 Rust-Python 绑定与改动文件强制类型检查，存量分批清理 |
| 高 | Python 3.11 下语法错误 | `web_dashboard/backend/risk_service.py:70` | **进入 P1 前修复**或显式升级最低 Python 版本并调整 CI |
| 高 | 根 README / DELIVERY_NOTES 与当前代码不一致 | 见 §3 | **P1 前更新根 README 状态说明**，避免后续阶段基于错误前提开发 |
| 高 | 永续风控保证金率/清算费率占位常量 | `DELIVERY_NOTES.md` §3e、`risk/README.md` | P1 数据模型显式标注来源与可信度，P9 前接真实交易所分档接口 |
| 高 | Hyperliquid 手写签名与 msgpack 不兼容 | `DELIVERY_NOTES.md` §3b | 任何 Hyperliquid 测试网连接前必须替换为审计过的库并做字节级比对 |
| 中 | Binance 缺 U/u/pu 序列校验与快照恢复；无 Gap Event | `adapters/binance/*_market_data.py` | P2 Rust 网关实现，P3 IPC 定义 Gap 语义 |
| 中 | 8 个 live 测试被默认排除，无真实网络验证 | `pytest --collect-only` | P2 起建立独立、显式、隔离的公开行情验证流程，禁止接真实交易账户 |
| 中 | `execution` 无跨进程幂等锁；合成成交 `fee=0` | `execution/README.md` Known limitations | P9 Rust OMS 设计时纳入事务与真实费用模型 |
| 低 | Ruff 1051 项（主要是 766 项 `FURB157`） | `docs/p0/ruff_statistics.txt` | 统一 ruff 配置后自动修复，不改变行为 |
| 低 | Rust 工具链未安装 | `cargo`/`rustc` 未找到 | 进入 P1 前安装 `rustup stable` + `rustfmt`/`clippy`/`rust-analyzer` |

## 9. P0 结论与 P1 准入条件

**结论**：现有仓库不是空壳，Python 层已有可用的统一模型、模拟/纸面交易、三套交易所适配器、执行器、风控链、回测与研究工具，613 个离线测试通过，80% 行覆盖率。适合按方案采用**渐进式 Rust 核心替换**，而非推倒重写。

但进入 P1 前必须先解决三项文档/环境阻塞：

1. 修复 `web_dashboard/backend/risk_service.py:70` 的 Python 3.11 语法不兼容，或将最低版本调整为 `>=3.12` 并同步 CI。
2. 更新根 README 的项目定位与状态，消除“Skeleton / 无真实交易所连接”与现有代码的矛盾。
3. 安装 Rust 原生 ARM64 工具链（`aarch64-apple-darwin`），否则无法执行 P1 的 `cargo fmt`/`clippy`/`test` 质量门禁。

以上三项均不属于 P0 的业务代码修改范围，留待你确认后作为 P1 的首批动作。

## 10. 证据文件

- `docs/p0/pytest_baseline.log` — `uv run pytest tests/ -v` 完整输出
- `docs/p0/mypy_baseline.log` — `uv run mypy .` 完整输出
- `docs/p0/ruff_statistics.txt` — `uv run ruff check . --statistics` 输出
- `docs/p0/ruff_concise.txt` — `uv run ruff check . --output-format concise` 输出
