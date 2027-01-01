# P6 开放式 TODO（第二轮 P6-TODO 收口后的状态）

> 本文件登记 P6「事件驱动回测」阶段**仍未自动执行**或仅**部分闭环**的事项：需要用户确认、或受当前环境/阶段范围限制而无法在本轮闭环的内容，均保留在此，避免被静默忽略。
> 本轮（用户指令「完成所有todo」第二轮）已对 P6-TODO-03~18 逐条实现或给出决策并实测；完成明细、测试数、基准与 soak 数据见 `docs/RUST_MIGRATION_PLAN.md` §9.6/§9.7、`docs/p6/DESIGN.md` §11、`docs/p6/BENCH.md`。

## A. 仍未执行 / 仍需用户确认

| ID | 事项 | 当前状态 | 需要确认/后续动作 |
| --- | --- | --- | --- |
| P6-TODO-01 | 将 P5 + P6（含本轮 P6-TODO 收口改动）推送到远端分支 `feature/rust-quant-engine` | **未 push**；本轮所有改动仍为本地工作区/本地提交；`main` 未动 | 是否允许推送开发分支、是否开 PR |
| P6-TODO-02 | 是否合并进 `main` 或打 tag | 未执行任何合并/打标 | 合并时机与目标分支/tag 策略 |
| P6-TODO-03（远端实跑） | `.github/workflows/ci.yml` 接入 P6 与远端实际运行 | **配置已修改**：`rust-arm64` 增加 `--no-default-features` 测试、golden `--expect-hash` 校验、6 项 bench + `bench_gate.py`；新增 `rust-linux`（ubuntu-latest：fmt + clippy/test `quant-backtest --no-default-features` + golden hash）；Python job 将 `tests/test_rust_backtest_interop.py`/`test_rust_backtest_pyo3.py` 纳入 `mypy --strict`（pytest 本身在 ubuntu 上运行）。**未推送，故远端 CI 尚未实跑** | push 后观察远端结果；若远端 macOS runner 性能与预算不符再调 `rust/scripts/bench_budget.json` |
| P6-TODO-04 | MSRV 1.88 实测 | **quant-backtest 已实测通过**：安装 `1.88.0-aarch64-apple-darwin` 后 `cargo +1.88.0 test -p quant-backtest` 76 passed（默认 feature）；`--no-default-features` 66 passed。**workspace 全量 MSRV 仍不满足**：`cargo +1.88.0 check --workspace --all-targets` 报 `iceoryx2-pal-posix@0.11.0`/`iceoryx2-pal-print@0.11.0` 需要 rustc 1.89（P3 引入，非 P6 新增），与 workspace `rust-version = "1.88"` 声明冲突 | 需决策：把 workspace `rust-version` 提升到 1.89（同步 P4/P5 文档/CI），或选择兼容 1.88 的 iceoryx2 版本（P3-TODO 范围） |
| P6-TODO-06（完整口径） | Margin 业务口径 | **已实现简化口径并测试**：维持保证金部分强平（deficit / relief_per_unit / 按数量步长向上取整 / 每轮单 symbol 重算）、`estimated_liquidation_price` 单仓解析预估、`PositionView.liquidation_price`、`portfolio_snapshot()`、funding 降低权益与可用保证金；`margin_rules` 2 项测试锁定 90.45 预估与 14.381 部分强平。**仍为简化孤立式账本**：无跨仓保证金池、分层维持保证金/风险限额档位、逐仓模式、ADL/保险基金；维护保证金/强平费率来自合约占位参数（`RiskParamSource::Placeholder`） | 若需与真实交易所逐档规则一致，需要业务确认口径与实盘参数来源（`VenueTier`/`Realtime`）；当前实现不宣称真实风控等价 |
| P6-TODO-07（可选 spike） | §8 自研 vs NautilusTrader/HftBacktest 复核 | **已复核并决策维持自研**：不做第三方原型集成 spike（避免新增重型依赖/Cargo.lock 膨胀/new MSRV 约束），理由与触发重新评估条件写入 `docs/p6/DESIGN.md` §8 | 如团队坚持用原型数据复核，需确认允许新增的依赖与 spike 范围 |
| P6-TODO-14（完整组合） | 多策略组合 / 多币种现金账户 | **已覆盖多 symbol + 单 quote 现金账本**（`candle_vs_tape` 多 symbol 共享现金测试；4-symbol bench/soak）；`pair_id` 跨所双腿与决策级组合净额检查已有测试。**未做**：多币种现金/汇率换算、期权/现货借券费、多策略实例间资金分配与组合级风控——P6 保持单策略、单 `quote_asset` | 需 P7/P9 明确组合回测口径（费用/融资/风控/资金分配）后再扩展 |

## B. 原 B 类条目收口状态（已实现/已决策/仍有限制的残余）

| ID | 事项 | 本轮结果 | 残余/限制 |
| --- | --- | --- | --- |
| P6-TODO-08 | Parquet / `quant-storage` 历史数据读入 | **已完成**：`src/storage.rs`（`load_storage_envelopes`/`load_storage_envelopes_with_offsets`，只读 `ParquetStore::open(...with_dedup(false))`、`read_raw_envelopes(&QueryFilter)`、按 `event_id` 去重、按 canonical ts 稳定排序、root 校验）、`Scenario::with_storage_events`、example/二进制 `--storage-root/--venue/--symbol/--start-ns/--end-ns`、`storage_replay` 5 项测试（反序写 store→加载重放复现 golden hash；P4 已提交 `fixtures/p4/parquet_sample` 读入 13 事件/过滤；CLI 二进制复现 golden hash） | 仅读 raw 层（P4 raw 保留全部 `EventEnvelope`）；标准化表/时间窗口跨分区下推仍由 `quant-storage` 既有过滤能力决定 |
| P6-TODO-09 | 真实策略与 `quant-features` 接入 | **已完成特征策略主路径**：`Strategy::on_event` 原始事件钩子；`src/feature_strategy.rs::FeatureMomentumStrategy`（`FeatureEngine` + 5 种 `FeatureSignal` + 阈值 `Target` + 仅目标变化下单）；`StrategySpec::FeatureMomentum`（`kind:"feature_momentum"`）；`feature_strategy` 3 项测试（成交/仓位/现金、成本敏感性、非法参数）；启用 `features` feature（默认开） | 仅提供特征驱动示例策略，未逐个移植 Python `strategy/` 具体策略，也未做真实策略收益对照（不宣称盈利能力）；与 P7 统一策略 trait 对齐待 P7 |
| P6-TODO-10 | 历史 L2 与 tape-vs-candle 对比 | **部分完成**：`candle_vs_tape` 测试对比 `allow_candle_range_fills=true/false`（同限价单 candle 触碰即成交 vs tape-only 等 trade print）；`storage_replay` 用 P4 样例回放；盘口/队列/trade print/gap 测试沿用 | 仓库仍无历史真实 L2 深度数据集与录制管线；未做真实深度下 market walk 冲击/队列位置敏感度报告 |
| P6-TODO-11 | 撮合模型细化 | **部分完成**：条件单 stop-market/stop-limit（`OrderRequest.stop_price`，GTC-only，half-up 取整，到达后待触发、K 线 high/low 或 trade 价触发、触发前不耗 TTL、触发后 TTL 从触发起算、未触达 backtest_end 撤销）；策略撤单 `StrategyAction::Cancel`（order_id/client_order_id/symbol AND、全 None 撤全部、同决策先撤后下、含未到达与待触发单）；`CancelReason::StrategyCancel`；`OrderReport.stop_price`（None 省略保持 golden JSON）；`matching_orders` 9 项测试 | 仍无冰山单/隐藏单/TWAP 子单、自成交预防、post-only、交易所级撮合优先级、盘口冲击/滑点随下单量模型；`queue_ahead` 仍为单计数器 |
| P6-TODO-12 | 性能优化与 bench 回归门禁 | **已完成本轮目标**：`working_by_symbol` 索引 + 到达/TTL 有序队列（`process_due` O(log n)）、`record_equity_curve` 开关（no-curve 降事件循环约 24%）、6 项 Criterion（新增 no-curve 与 4-symbol 4000 事件）、`rust/scripts/bench_gate.py` + `bench_budget.json`（2–3× 基线预算，已接入 CI）；实测见 `docs/p6/BENCH.md`（全部 OK） | 限价触碰场景相对首轮约 +10%（≈5.93 ms vs 5.36 ms，索引/定时器登记开销，连续测量波动 ±；仍在预算内）；数千并发挂单/价格优先队列索引未做 |
| P6-TODO-13 | 指标比率末位与 Python 差异 | **已决策**：保留 `rust_decimal` 原生除法（不强制模拟 Python 28 位有效数字舍入）；对照测试容差 1e-20（比率）/1e-9（Sharpe）与原因在 `docs/p6/DESIGN.md` §5.1/§6.2 与测试 docstring 声明；现金/费用/逐笔 PnL/仓位/权益精确相等 | 若未来要求逐位一致需另立需求实现 Python 舍入语义并同步改测试/文档 |
| P6-TODO-14 | 多策略/多资产 | 见 A 类 P6-TODO-14（多 symbol 已支持并测；多币种/多策略组合待口径） | 同 A |
| P6-TODO-15 | PyO3 绑定 | **已完成**：`quant-py` 新增 `run_backtest_scenario_json(scenario_json, events_jsonl=None)` 与 `backtest_replay_hash(...)`、`backtest_err_to_py`（Event→既有映射；Arithmetic→`QuantArithmeticError`；Json/InvalidConfig/InvalidScenario/MissingContract/OutOfOrderTimestamp 等→`ValueError`）；`stubs/crypto_quant_core.pyi` 同步；`quant-py` 以 `default-features=false` 引用 `quant-backtest`（扩展不链接 DuckDB/storage）；maturin 重建成功；`tests/test_rust_backtest_pyo3.py` 6 passed；ruff/mypy --strict 通过 | 仅字符串 JSON 往返（无对象直传/GIL 优化）——与 P5 PyO3 风格一致，登记为可选后续 |
| P6-TODO-16 | 错误边界覆盖 | **已完成**：`BacktestError::HashMismatch`（显示 `replay hash mismatch: expected ..., got ...`，CLI/二进制非零退出）；`runtime_options` 3 项（funding 单步 >100,000 边界返回 `Arithmetic` 而非循环；`Decimal::MAX` 溢出返回 `Arithmetic`；`record_equity_curve=false` 行为）；`cli_exit_code` 4 项（hash 不匹配退出码/stderr、缺失 scenario、未知参数、无 `--output` 输出 JSON） | 极端超长事件流/超大数值的 fuzz/属性测试未做 |
| P6-TODO-17 | Linux / Windows 验证 | **CI 配置已覆盖 Linux 轻量路径**：新增 `rust-linux`（ubuntu-latest：fmt + `quant-backtest` clippy/test `--no-default-features` + golden hash）；Python job（ubuntu-latest）运行含 `test_rust_backtest_interop.py`/`test_rust_backtest_pyo3.py` 的全量 pytest；`quant-backtest` 无平台相关代码、`#![forbid(unsafe_code)]` | 本机仍仅 macOS ARM64 实跑，**远端 CI 未推送实跑**；Windows 未配置/未验证 |
| P6-TODO-18 | rustdoc 示例/API 稳定性 | **已完成示例测试**：crate 级 2 个 doctest（golden 实跑断言 hash `c6370382d9acc7d3d5ec07cffec6d9b8` + storage `no_run` 且 feature 关时 `cfg` 跳过），默认与 `--no-default-features` 下 `cargo test --doc` 均 2 passed；README/文档同步更新 | 公开 API 仍为 0.1.0 未承诺 semver 稳定；后续 API 变更需同步 tests/README |

## C. 前序阶段遗留（仍然有效）

| ID | 事项 | 说明 |
| --- | --- | --- |
| P5-TODO-01/02、P4-TODO-01/02 | 推送 P4/P5 提交、合并 `main`/打 tag | 仍有效；P6-TODO-01/02 已合并登记推送与合并确认 |
| P5-TODO-03、P4-TODO-03 | CI 接入 P4/P5 新 crate、DuckDB 构建与 PyO3/maturin 步骤 | 仍有效；P6 的 CI 接入见 P6-TODO-03 |
| P4-TODO-04、P5-TODO-04 | MSRV 1.88 实测 | 部分解决：`quant-backtest` 在 1.88 实测通过；但 workspace 中 `iceoryx2-pal-posix`/`iceoryx2-pal-print` 0.11 要求 rustc 1.89，需统一 `rust-version` 或降级 iceoryx2（见 P6-TODO-04） |
| P4-TODO-05/06、P5-TODO-05 | 长时 soak、compaction/retention | 仍有效；P6 回测 soak 已在本轮执行（见 BENCH §5），但 P4 存储层/P5 特征长时 soak 未做 |
| P4-TODO-07、P5-TODO-12 | 适配器产出 OI/清算/metadata | 仍有效；P6 已消费 `LiquidationEvent` 更新 mark，历史 L2/OI/liquidation 数据回放仍缺真实数据集（见 P6-TODO-10） |
| P4-TODO-08/09/10/11/13/14 | raw 层保存原始帧、schema evolution 高级形态、DuckDB 依赖合规/`cargo-deny`、多写者并发、从 raw 重建/compaction CLI、与 Python 旧 Parquet 布局统一 | 仍有效（P6 不改存储层） |
| P5-TODO-06/07/08/09/10/11/13/14/15/16 | 特征落盘与 `quant-storage` 集成、乱序/水位线、多 symbol 调度扩展、跨所 lag/对齐限制、波动/斜率/失衡口径、funding/OI 口径、特征输出到存储/IPC、Python 绑定直传/GIL、未消费事件、特征性能优化与 bench 回归 | 仍有效（P6 未改 `quant-features`；P6 的 `feature_momentum` 已实际消费特征引擎，但未与 P5 跨所特征/落盘联动） |
| P5-TODO-17/18、P4-TODO-12 | Linux/Windows 验证 | 仍有效；见 P6-TODO-17（CI 配置已加 Linux 轻量 job，Windows 未做） |
| P3-TODO-07/08/09/10/11/12/13/14 | iceoryx2 崩溃恢复、Linux、SHM 对端关闭检测、UDS 重连、tokio 异步适配、SignalGate 跨所联动、大快照 codec/UDS 延迟优化 | 仍有效（P6 未改 transport） |
| P2-TODO-05/12/13/14 | 真实行情长时 soak、Hyperliquid coin 规范化、多 symbol 快照串行/重连退出码、`quant-gateway` bench/tests/tracing | 仍有效（P6 未改网关/适配器） |

## D. 验证方式

- 每次改动 `quant-backtest` 的引擎/配置/指标/哈希或 `fixtures/p6` 后，检查本文件与 `docs/p6/DESIGN.md`、`docs/p6/BENCH.md` 是否需要更新；A 类条目须经用户确认后再执行。
- 本文件不作为跳过测试的借口：P6 的确定性（分块/重复/storage 回放哈希一致）、无 look-ahead（前缀一致）、盘口/队列/部分成交/拒单/延迟/TTL/IOC/FOK/reduce-only/精度/风控/funding/保证金部分强平/预估强平价/条件单/策略撤单/跨所双腿/特征策略/golden fixture/Python 基线对照/PyO3 入口均真实运行并通过，见 `docs/RUST_MIGRATION_PLAN.md` §9.6/§9.7。
- 建议每次改动前先跑 `cargo test --manifest-path rust/Cargo.toml -p quant-backtest`（及 `--no-default-features`）与 `uv run --no-sync pytest tests/test_rust_backtest_interop.py tests/test_rust_backtest_pyo3.py -q`；改动热路径后复跑 `cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2 && python3 rust/scripts/bench_gate.py` 对比 `docs/p6/BENCH.md` 量级与预算；改动 fixture 后需同步更新 `fixtures/p6/golden_result.json` 与 `tests/fixture_golden.rs` 中的期望 hash 与手算断言。
