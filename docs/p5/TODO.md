# P5 开放式 TODO（需用户确认或被环境/阶段范围阻塞的事项）

> 本文件记录 P5「订单流特征」阶段**未自动执行**的事项：需要用户逐项确认、或受当前环境/阶段范围限制而无法在本轮闭环的内容，均在此登记，避免被静默忽略。
> 已完成内容与实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.5、`docs/p5/DESIGN.md`、`docs/p5/BENCH.md`。

## A. 需要用户确认后才能执行（本轮按要求跳过）

| ID | 事项 | 当前状态 | 需要用户确认什么 |
| --- | --- | --- | --- |
| P5-TODO-01 | 将 P4 + P5 提交推送到远端分支 `feature/rust-quant-engine` | 本地提交（见 `git log`：P4 `217f4f1`、P5 另见最新提交），**未 push**；`main` 保持不动 | 是否允许推送开发分支；是否需要开 PR |
| P5-TODO-02 | 是否合并进 `main` 或打 tag | 未执行任何合并/打标 | 合并时机与目标分支策略 |
| P5-TODO-03 | GitHub Actions 远端实跑（`rust-arm64` on `macos-14`） | 仅本机 macOS 26.5.2 ARM64 验证；`.github/workflows/ci.yml` 尚未把 `quant-features` 的 bench、`tests/test_rust_features.py` 纳入门禁（与 P4 的 `quant-storage`/DuckDB 依赖构建一并待接入）；`test_rust_features.py` 依赖 maturin 重建扩展，CI 需确认 job 步骤顺序 | 是否推送后观察远端 CI；是否允许本轮直接修改 `ci.yml` 加入 P5 步骤（涉及 CI 配置变更，需确认） |
| P5-TODO-04 | MSRV 声明与实测 | workspace `rust-version = "1.88"`（沿用 P4，因 arrow/parquet/duckdb）；`quant-features` 本身未新增声明高 MSRV 的依赖，但只在 `rustc 1.101.0` 实测，未在 1.88 编译器验证（承 P4-TODO-04） | 是否补 MSRV 1.88 CI job 或固定工具链 |
| P5-TODO-05 | 大规模/长时 soak 与内存增长 | 仅测试小规模流（~186 事件、fixtures 13 事件）与 1000 事件 bench；未测多 symbol × 100ms 周期 × 百万事件的吞吐/内存曲线，也未验证 `bar_closes`/`pair_samples`/状态清理在长时间运行下的稳定性 | 是否需要本机执行更大规模压测及资源预算 |
| P5-TODO-06 | 特征落盘与 `quant-storage` 集成的方案 | P5 只做内存计算；是否把 `FeatureBar` 作为新表写入 Parquet（表名/schema/分区/Decimal 精度/去重）、是否通过 IPC 流式输出、保留策略均未实现，也未改动 `quant-storage` | 是否需要 P5.1 增加 features 表/落盘 CLI，与 P4 的 schema evolution/口径如何衔接 |

## B. 环境 / 阶段范围导致未完成

| ID | 事项 | 原因 / 证据 | 后续动作 |
| --- | --- | --- | --- |
| P5-TODO-07 | 乱序/水位线缓冲与重放排序 | 引擎要求 effective ts 全局非递减，倒退即返回 `OutOfOrderTimestamp` 且不改状态（`tests/edge_cases.rs::out_of_order_timestamp_is_rejected_with_symbol_context`）；来自多所的 IPC 事件可能乱序，当前由调用方保证有序 | 若上游真乱序，需加按 symbol 的 watermark/允许迟到窗口（迟到事件丢弃或回填已发 bar 会影响无 look-ahead 语义，需先定策略） |
| P5-TODO-08 | 多 symbol 扩展性与事件时钟调度 | `close_due_bars` 每个事件扫描所有 symbol 状态（O(symbols)），`states` 用 `BTreeMap`；单 symbol bench 无法体现 symbol 数增长成本 | symbol 数较大时改为按 `window_close_ns` 的最小堆或每 symbol 独立定时器；补多 symbol bench |
| P5-TODO-09 | 跨所 lead-lag 的覆盖与对齐限制 | 仅支持 `lag >= 1`（同 bar 领先不支持）；bar 必须按 `window_open_ns` 精确对齐，缺失 bar 直接跳过、不 forward fill；每个 follower 只能配一个 leader；未处理交易所时钟偏差/延迟；样本 <3 对返回 0 | 若需研究同 bar/多 leader/多 lag 组合，扩展 `CrossVenuePair`（多 lag/多 leader）并定义缺失 bar 填充策略；P6 跨所回测再对齐延迟模型 |
| P5-TODO-10 | 成交/波动/斜率口径的进一步细化 | `realized_vol` 为 bar 内相邻成交对数收益平方和开方（非年化、未做子采样或已实现核估计）；`slope` 以毫秒为时间分辨率且成交量未加权；`trade_imbalance` 直接依赖适配器给的 `TickSide`（Binance `aggTrade` 的 `m` 标志），无逐笔成交主动方推断 | 若策略需要，可增加年化/多周期波动、成交量加权斜率、按成交额加权的失衡等派生特征（保持精确 Decimal 或明确转为 f64 的规格） |
| P5-TODO-11 | Funding/OI 的特征口径细节 | `funding_zscore` 用总体标准差（除以 n）与最近 `funding_window` 个原始观测，不区分 `is_settled` 与预测值，不按结算周期重采样；`oi_delta` 以「上一 bar 末 OI / 本 bar 首观测」作开盘，跨 gap/重启无补齐；`oi_delta_pct` 开盘 OI 为 0 时取 0 | 确认业务口径：是否只用 `is_settled=true`、是否按资金费率结算边界（8h）计算 z-score、OI 用合约张数还是名义价值 |
| P5-TODO-12 | 上游适配器尚未产出 OI / metadata / liquidation | `quant-events` 与 `quant-storage` 已支持三类事件（P4），但 `quant-binance`/`quant-hyperliquid` 未订阅/解析 `openInterest`/`forceOrder`/`exchangeInfo` 等（承 P4-TODO-07）；因此实时链路下 `oi_delta`/`oi_delta_pct` 恒为 0、`funding_zscore` 仅由 `markPrice`/`activeAssetCtx` 的 funding 更新驱动 | 在适配器层补订阅/解析与 fixture 录制后即可直接喂给 `FeatureEngine`；P5 的测试用合成/样例事件覆盖这些特征 |
| P5-TODO-13 | 特征输出到存储/IPC 与在线服务化 | 没有 `FeatureBar` 的 Parquet 表、DuckDB 视图、IPC 发布器或常驻特征服务 CLI；CLI 示例仅为离线 JSONL→stdout；`FeatureBar` 已实现 `Serialize`/`Deserialize` 与 `to_dict()` 可直接复用 | 与 P5-TODO-06 一起决策；若做在线服务，需定义 bar 发射到 IPC/storage 的至少一次/背压语义，并复用 P4 的 `event_id` 去重思路 |
| P5-TODO-14 | Python 绑定仅暴露 JSON 字符串入口 | `PyFeatureEngine.on_event_json`/`on_events_json` 接受 JSON 字符串而非已构造的 `PyOrderBookSnapshot` 等对象；返回值为字符串 Decimal 而非 `Decimal` 对象；批量调用未释放 GIL；无 pandas/numpy 批量导出助手 | 若 Python 研究层需要更低开销，可增加对象直传/`Decimal` 返回/数组化输出，并评估 `py.allow_threads` 批量路径；注意保持精确十进制边界 |
| P5-TODO-15 | `Liquidation`/`Candle`/`InstrumentMetadata` 未参与特征 | 三类事件仅推进引擎时钟（仍校验、不丢弃）；未用 K 线收盘作为跨所 close mark 回退，未用清算流做清算级联特征，未用合约规格做名义化 | 若 P7 策略需要，按明确公式扩展 `FeatureValues`（需同步 schema/测试/文档），避免把「占位 0」误读为真实特征 |
| P5-TODO-16 | 性能优化与回归门禁 | trade 路径约 9.5 µs/事件（每笔 `Decimal::ln` + Decimal 乘除），book 路径约 0.86 µs/事件；无 bench 回归阈值，bench 未覆盖多 symbol/100ms；CLI 示例的 JSON 序列化成本未计入 bench | 评估低成本精确 `ln`（如定点数多项式近似 + 误差界测试）或按需跳过 `realized_vol`；在 CI 加 bench 阈值需先有稳定 runner；把 `FeatureBar` 序列化纳入 bench |
| P5-TODO-17 | Linux / Windows 跨平台验证 | 仅在 macOS 26.5.2 ARM64 实跑（与 P3/P4 相同）；`rust_decimal` 纯 Rust 实现理论跨平台，但未在 Linux 实跑 `cargo test -p quant-features` 与 PyO3 测试 | 在 Linux runner 跑全 workspace 测试与 `tests/test_rust_features.py`（与 P4-TODO-12 合并处理） |
| P5-TODO-18 | `quant-features` 文档的 rustdoc 示例/API 稳定性 | crate README、`docs/p5/*`、crate 级 rustdoc 已写；无独立 rustdoc `examples` 编译测试（doctest 目前仅 P4 的 1 个）；公开 API 仍为 0.1.0 未承诺稳定 | 后续如对外暴露，补 doctest 与 semver 策略 |

## C. 前序阶段遗留（仍然有效）

| ID | 事项 | 说明 |
| --- | --- | --- |
| P4-TODO-01/02 | 推送 P4（及 P3）提交、合并 `main`/打 tag | 仍有效；P5-TODO-01/02 已合并登记 P4+P5 推送与合并确认 |
| P4-TODO-03 | CI 接入 P4 新 crate 与 DuckDB 构建 | 仍有效；P5 的 CI 接入同列 P5-TODO-03 |
| P4-TODO-04 | MSRV 1.88 实测 | 仍有效；见 P5-TODO-04 |
| P4-TODO-05/06 | 长时 soak、compaction/retention | 仍有效；P5 的特征落盘/保留见 P5-TODO-06 |
| P4-TODO-07 | 适配器产出 OI/清算/metadata | 仍有效；直接影响 P5 的 `oi_delta`/`funding_zscore` 在线可用性，见 P5-TODO-12 |
| P4-TODO-08 | raw 层保存交易所原始帧 | 仍有效 |
| P4-TODO-09 | schema evolution 高级形态 | 仍有效；若 P5.1 加 features 表需一并考虑 |
| P4-TODO-10 | DuckDB 依赖构建/合规、`cargo-deny` | 仍有效；P5 未新增运行时依赖（仅 dev 依赖 `clap`/`criterion`，已在 workspace 中），仍需在引入 `cargo-deny` 时核验 |
| P4-TODO-11 | 多写者并发写同一 root | 仍有效（P5 不写盘） |
| P4-TODO-12 | Linux / Windows 验证 | 仍有效；见 P5-TODO-17 |
| P4-TODO-13 | 从 raw 重建 standardized / compaction CLI | 仍有效 |
| P4-TODO-14 | 与 Python 旧 Parquet 布局统一 | 仍有效；与 P5-TODO-06 的 features 表设计相关 |
| P3-TODO-07/08/09/10/11/12/13/14 | iceoryx2 崩溃恢复、Linux、SHM 对端关闭检测、UDS 重连、tokio 异步适配、SignalGate 跨所联动、大快照 codec/UDS 延迟优化 | 仍有效（P4/P5 未改 transport） |
| P2-TODO-05/12/13/14 | 真实行情长时 soak、Hyperliquid coin 规范化、多 symbol 快照串行/重连退出码、`quant-gateway` bench/tests/tracing | 仍有效（P5 未改网关/适配器） |

## D. 验证方式

- 每次改动 `quant-features`/`quant-orderbook::top_*`/`quant-py` 的特征绑定后，检查本文件与 `docs/p5/DESIGN.md`、`docs/p5/BENCH.md` 是否需要更新；A 类条目须经用户确认后再执行。
- 本文件不作为跳过测试的借口：P5 的离线批量==在线增量（9 档周期）、分块一致性、JSON 助手一致性、无 look-ahead（前缀截断与未来事件扰动）、gap/snapshot-only 失效、精确特征数学、PyO3 绑定（精确值/参数/错误映射/reset）均真实运行并通过，见 `docs/RUST_MIGRATION_PLAN.md` §9.5。
- 建议在每次改动前先跑 `cargo test -p quant-features` 与 `uv run --no-sync pytest tests/test_rust_features.py -q`，并在改动热路径后复跑 `cargo bench -p quant-features --bench feature_bench -- --warm-up-time 1 --measurement-time 2` 对比 `docs/p5/BENCH.md` 的量级。
