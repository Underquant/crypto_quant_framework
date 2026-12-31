# P6 开放式 TODO（需用户确认或被环境/阶段范围阻塞的事项）

> 本文件记录 P6「事件驱动回测」阶段**未自动执行**的事项：需要用户逐项确认、或受当前环境/阶段范围限制而无法在本轮闭环的内容，均在此登记，避免被静默忽略。
> 已完成内容与实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.6、`docs/p6/DESIGN.md`、`docs/p6/BENCH.md`。

## A. 需要用户确认后才能执行（本轮按要求跳过）

| ID | 事项 | 当前状态 | 需要用户确认什么 |
| --- | --- | --- | --- |
| P6-TODO-01 | 将 P5 + P6 提交推送到远端分支 `feature/rust-quant-engine` | 本地提交（P5 `211faba`，P6 见最新提交），**未 push**；`main` 保持不动 | 是否允许推送开发分支；是否需要开 PR |
| P6-TODO-02 | 是否合并进 `main` 或打 tag | 未执行任何合并/打标 | 合并时机与目标分支策略 |
| P6-TODO-03 | GitHub Actions 远端实跑与 CI 接入 P6 | 仅本机 macOS 26.5.2 ARM64 验证；`.github/workflows/ci.yml` 尚未加入 `quant-backtest` 的 `cargo test -p quant-backtest`、bench、example golden 校验与 `tests/test_rust_backtest_interop.py`（后者需要 `cargo build -p quant-backtest --example backtest` 或预编译 debug example）；与 P4/P5 的 CI 接入一并待确认 | 是否推送后观察远端 CI；是否允许本轮直接修改 `ci.yml` 加入 P6 步骤（涉及 CI 配置变更，需确认） |
| P6-TODO-04 | MSRV 声明与实测 | workspace `rust-version = "1.88"`（沿用 P4，因 arrow/parquet/duckdb）；`quant-backtest` 未新增第三方运行时依赖，但只在 `rustc 1.101.0` 实测，未在 1.88 编译器验证（承 P4-TODO-04） | 是否补 MSRV 1.88 CI job 或固定工具链 |
| P6-TODO-05 | 大规模/长时 soak 与内存增长 | 仅测小规模场景（golden 5 事件、测试 ~10 事件、bench 1000 事件）与 43 项 Rust 测试；未测百万级事件 × 多 symbol 的耗时/内存曲线、`fills/orders/equity_curve` 向量增长与工作单扫描退化 | 是否需要本机执行更大规模压测及资源预算 |
| P6-TODO-06 | Margin 模式业务口径确认 | 当前为简化孤立式账本：现金只受费用/资金费/已实现盈亏影响、未实现盈亏盯市、初始保证金准入（单一 `leverage`）、维持保证金按合约占位参数（`RiskParamSource::Placeholder`）触发全额强平、资金费只调整现金而不直接改保证金要求；无跨仓保证金池/分层维持保证金/强平价估算/ADL/保险基金/部分强平 | 是否按真实交易所规则（全仓/逐仓、风险限额档位、强平价与部分强平、资金费对可用保证金）细化；是否需要维护参数来自实盘档位（`VenueTier`/`Realtime`）而非占位值 |
| P6-TODO-07 | P6 自研 vs 外部框架（§8）复核 | 本轮按 §8 结论采用自研最小事件循环（`docs/p6/DESIGN.md` §8 书面对比），未做 NautilusTrader/HftBacktest 原型集成 spike | 若团队希望以实际原型数据复核对比，确认是否允许新增第三方依赖与 spike 范围（会增大 `Cargo.lock`/构建时间，可能引入新 MSRV 约束） |

## B. 环境 / 阶段范围导致未完成

| ID | 事项 | 原因 / 证据 | 后续动作 |
| --- | --- | --- | --- |
| P6-TODO-08 | Parquet / `quant-storage` 历史数据读入 | 引擎当前输入为 `Scenario` JSON（内嵌事件）或 `events.jsonl`（逐行 `EventEnvelope`）；未实现从 `quant-storage` Parquet 表（candles/trades/funding/...）读取并转换为事件流/场景的回放 CLI 或 Rust 加载器；Python 侧 `backtest/data_replay.py` 仅用于旧基线 | 增加 `quant-storage` → `EventEnvelope` 回放适配/CLI（按 hive 分区与时间窗口读取、复用 P4 事件 schema 与去重 `event_id`），并将 `fixtures/p4` 数据接入回归测试 |
| P6-TODO-09 | 真实策略与特征引擎接入 | 只用内置 `scripted_targets`/`scripted_orders`/`noop` 验证；未实现 `quant-features` 输出驱动策略，也未将 Python `strategy/` 具体策略移植到 Rust 或做真实策略对照；未与 P7 的策略 trait 对齐 | P7 定义统一 `Strategy` trait 后，把 `quant-features` 特征/信号作为 `MarketView` 扩展或独立特征输入接入；补真实策略对照与成本敏感性分析（仍不宣称盈利能力） |
| P6-TODO-10 | 历史 L2 盘口/逐笔深度回放 | 盘口撮合、队列位置、trade print 触发、盘口 gap 失效均已实现并有单测，但仓库尚无历史 L2 深度数据集与回放管线；当前盘口测试用合成 snapshot/delta；candle 触碰模型默认开启（`allow_candle_range_fills=true`） | 录制/导入 L2 快照与增量历史，比较 candle-range 模型与 tape-only（`allow_candle_range_fills=false`）结果差异；补真实深度下 market walk/队列位置敏感度报告 |
| P6-TODO-11 | 撮合模型细化 | 单计数器 `queue_ahead`；K 线路径未知（触及即按 `[low, high]` 与成交量近似）；无隐藏单/冰山单、无止损/条件单/冰山/TWAP 子单、无交易所级撮合优先级/自成交预防；盘口 walk 吃全部档位但策略视图仅 25 档；无市场冲击/滑点与下单量相关模型 | 按 P7 需要增加条件单、队列概率/成交概率模型、盘口重建快照恢复与冲击模型；保持 `allow_candle_range_fills` 双模式可对比 |
| P6-TODO-12 | 性能优化与 bench 回归门禁 | 4 项 bench 显示 noop ≈1.10 µs/事件、限价触碰 ≈5.36 µs/事件（每事件扫描全部工作单 `resting_limit_ids` O(working)）、盘口 ≈1.91 µs/事件；每事件都记录权益点；bench 未纳入 CI、无阈值告警；未测多 symbol/百万事件 | 工作单按 symbol/价格索引、可选关闭逐事件权益点、批量/流式输出；在稳定 runner 上设 bench 阈值与多 symbol bench |
| P6-TODO-13 | 指标比率末位与 Python 差异统一 | `total_return_pct`/`max_drawdown_pct`/`profit_factor` 因 `rust_decimal` 与 Python 28 位 Decimal 除法舍入不同，末 1–4 位可能不同（相对 ≤1e-25）；`sharpe_ratio` 因 Python 先 Decimal 除后转 float、Rust 先转 f64 再除，差数个 float ulp（相对 ≤1e-12）；测试已用 1e-20/1e-9 容差并在 DESIGN/BENCH 声明 | 如需要逐位一致，评估在指标除法处按 Python `decimal` 舍入模式实现固定 28 位舍入（或统一固定 scale/rounding），并同步更新容差断言与文档；当前不影响经济语义 |
| P6-TODO-14 | 多策略/组合与多资产现金账户 | 单策略实例、单 `quote_asset` 现金账户、线性永续+现货模型；无多币种现金/汇率、无期权、无现货保证金/借券费、无多策略资金分配与组合级风控（仅决策级单组合净额检查） | 若 P7/P9 需要组合回测/资金分配，扩展账户模型与策略组合调度；需先确定口径（费用/融资/风控） |
| P6-TODO-15 | PyO3 绑定与 Python 研究侧便捷入口 | P6 未新增 `quant-py` 绑定：Python 侧目前通过 subprocess 调 Rust example（`tests/test_rust_backtest_interop.py`）或直接使用旧 `backtest/engine.py`；无 `PyBacktestEngine`/scenario 构造器/结果对象直传 | 如需 Python 研究层直接调 Rust 引擎，增加 `quant-py` 暴露（JSON 输入/输出或对象直传、Decimal 精确字符串、错误映射）并同步存根与测试 |
| P6-TODO-16 | 错误/边界覆盖补强 | 现有 43 项覆盖主路径与多数错误（MissingContract、乱序、非法 K 线、坏 schema、坏 JSONL 行号、非法配置、盘口 gap、margin 不足、FOK 不足、强平等）；未专门覆盖：funding 单步 >100,000 边界触发 `Arithmetic`、极端 Decimal 溢出/`checked_*` 失败、超长事件流/超大数值、`--expect-hash` 不匹配退出码的 Rust 集成测试（example 层） | 补针对上述错误路径的单元/集成测试与 CLI 退出码测试；对 `MAX_FUNDING_BOUNDARIES_PER_STEP` 等常量给边界测试 |
| P6-TODO-17 | Linux / Windows 跨平台验证 | 仅在 macOS 26.5.2 ARM64 实跑；`quant-backtest` 纯 Rust、无平台相关代码（`#![forbid(unsafe_code)]`），但未在 Linux/Windows 实跑测试与 bench | 在 Linux runner 跑 `cargo test -p quant-backtest` 与 `tests/test_rust_backtest_interop.py`（与 P4/P5-TODO 合并处理） |
| P6-TODO-18 | 文档 rustdoc 示例/API 稳定性 | crate README、`docs/p6/*`、crate 级 rustdoc 已写；README 中 Rust 用法片段为示意（非 doctest，未编译），无独立 rustdoc 示例测试；公开 API 仍为 0.1.0 未承诺稳定 | 后续补可编译 doctest 与 semver 策略；如 API 变化同步 `tests/` 与 README 示例 |

## C. 前序阶段遗留（仍然有效）

| ID | 事项 | 说明 |
| --- | --- | --- |
| P5-TODO-01/02、P4-TODO-01/02 | 推送 P4/P5 提交、合并 `main`/打 tag | 仍有效；P6-TODO-01/02 已合并登记推送与合并确认 |
| P5-TODO-03、P4-TODO-03 | CI 接入 P4/P5 新 crate、DuckDB 构建与 PyO3/maturin 步骤 | 仍有效；P6 的 CI 接入见 P6-TODO-03 |
| P4-TODO-04、P5-TODO-04 | MSRV 1.88 实测 | 仍有效；见 P6-TODO-04 |
| P4-TODO-05/06、P5-TODO-05 | 长时 soak、compaction/retention | 仍有效；P6 的大规模回测 soak 见 P6-TODO-05 |
| P4-TODO-07、P5-TODO-12 | 适配器产出 OI/清算/metadata | 仍有效；P6 已消费 `LiquidationEvent` 更新 mark，但无历史 OI/liquidation 回放数据（见 P6-TODO-08/10） |
| P4-TODO-08/09/10/11/13/14 | raw 层保存原始帧、schema evolution 高级形态、DuckDB 依赖合规/`cargo-deny`、多写者并发、从 raw 重建/compaction CLI、与 Python 旧 Parquet 布局统一 | 仍有效（P6 不改存储层） |
| P5-TODO-06/07/08/09/10/11/13/14/15/16 | 特征落盘与 `quant-storage` 集成、乱序/水位线、多 symbol 调度扩展、跨所 lag/对齐限制、波动/斜率/失衡口径、funding/OI 口径、特征输出到存储/IPC、Python 绑定直传/GIL、未消费事件、特征性能优化与 bench 回归 | 仍有效（P6 未改 `quant-features`；P6 的跨所双腿延迟/`pair_id` 已用于回测场景，但未与 P5 跨所特征联动） |
| P5-TODO-17/18、P4-TODO-12 | Linux/Windows 验证 | 仍有效；见 P6-TODO-17 |
| P3-TODO-07/08/09/10/11/12/13/14 | iceoryx2 崩溃恢复、Linux、SHM 对端关闭检测、UDS 重连、tokio 异步适配、SignalGate 跨所联动、大快照 codec/UDS 延迟优化 | 仍有效（P6 未改 transport） |
| P2-TODO-05/12/13/14 | 真实行情长时 soak、Hyperliquid coin 规范化、多 symbol 快照串行/重连退出码、`quant-gateway` bench/tests/tracing | 仍有效（P6 未改网关/适配器） |

## D. 验证方式

- 每次改动 `quant-backtest` 的引擎/配置/指标/哈希或 `fixtures/p6` 后，检查本文件与 `docs/p6/DESIGN.md`、`docs/p6/BENCH.md` 是否需要更新；A 类条目须经用户确认后再执行。
- 本文件不作为跳过测试的借口：P6 的确定性（分块/重复回放哈希一致）、无 look-ahead（前缀一致）、盘口/队列/部分成交/拒单/延迟/TTL/IOC/FOK/reduce-only/精度/风控/funding/保证金强平/跨所双腿、golden fixture 与 Python 基线对照（4 项）均真实运行并通过，见 `docs/RUST_MIGRATION_PLAN.md` §9.6。
- 建议每次改动前先跑 `cargo test --manifest-path rust/Cargo.toml -p quant-backtest` 与 `uv run --no-sync pytest tests/test_rust_backtest_interop.py -q`；改动热路径后复跑 `cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2` 对比 `docs/p6/BENCH.md` 量级；改动 fixture 后需同步更新 `fixtures/p6/golden_result.json` 与 `tests/fixture_golden.rs` 中的期望 hash 与手算断言。
