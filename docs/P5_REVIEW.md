# P5 代码评审报告（订单流特征引擎）

> 评审对象：本地提交 `211faba feat: add incremental order-flow feature engine with PyO3 bindings (P5)`（分支 `feature/rust-quant-engine`，**未推送**，`origin` 停在 `a2d2065`）。
> 评审方式：与 P1–P4 相同的独立只读评审——不修改任何实现代码，仅复跑全套质量门禁、独立核验声称数字、逐模块审查源码后输出本报告。
> 评审时间：2027-01-01 07:12–07:20（GMT+8）。评审快照哈希在全部 Rust/Python 门禁完成（07:13:18）后未变；并行会话的 P6 首个改动（`rust/Cargo.toml` 增加 `quant-backtest`，07:15:55）发生在门禁完成之后，**评审基线干净**。工作区在评审期间出现的 P6 未跟踪文件不纳入本报告结论。

## 1. 评审范围

| 路径 | 内容 | 规模 |
| --- | --- | --- |
| `rust/crates/quant-features` | 新 crate：9 档周期、14 类特征、增量引擎、checked Decimal 数学、逐 symbol 状态机 | 约 1,940 行源码 + 1,270 行测试 + bench + 示例 |
| `rust/crates/quant-orderbook` | 新增 `L2OrderBook::top_bids/top_asks`（`lib.rs:444/454`，纯只读 best-first 读取） | +20 行 |
| `rust/crates/quant-py` | `PyFeatureInterval/PyFeatureValues/PyFeatureBar/PyFeatureEngine`、`compute_features_batch_json`、`feature_intervals`、错误映射 | +505 行 |
| `stubs/crypto_quant_core.pyi` | 上述类的类型存根 | +118 行 |
| `tests/test_rust_features.py` | Python 侧 5 项测试 | +403 行 |
| `fixtures/p5/sample_events.jsonl` | 13 条排序样例（P4 样例按 effective ts 排序并重编号，覆盖全部 `MarketEvent` 变体与 2 venue） | 13 行 |
| `docs/p5/{DESIGN,BENCH,TODO}.md`、crate README、迁移计划 §5/§9.5、`rust/README.md` | 设计/基准/待确认文档 | 约 900 行 |

P5 对 `quant-ipc`/`quant-storage`/`quant-gateway`/`quant-binance`/`quant-hyperliquid`/`market-gateway`/`storage-sink` **零改动**，范围干净。

## 2. 评审结论

**P5 是五个阶段中正确性设计最严格的一轮，无阻断项，具备推送条件。**

- 全部 14 类特征公式与文献标准定义逐一比对无误（见 §4）；离线批量 == 在线增量在**构造上同源**（`compute_batch` 就是新建引擎逐条驱动），并用 9 档周期 × 分块 × JSON × 前缀截断 × 未来事件扰动五类测试锁定；
- 无 look-ahead 测试为**双向强验证**（前缀 bar 逐字段相等 + 未来事件扰动后过去 bar 不变且未来 bar 确实改变），是迁移计划「无 look-ahead 测试」验收条款的高质量落实；
- 全程精确 Decimal、`unsafe_code = "forbid"`、无 panic 路径、错误类型完整；
- 官方文档（DESIGN/BENCH/TODO/迁移计划 §9.5）与实测**全部吻合，零漂移**（含 audit 416 deps、CLI 摘要 `{"events":13,"bars":4,"symbols":2}`、`mypy --strict` 2 文件 0 错误等细节数字），是 P2 时期「文档假绿」问题的反面样板；
- 上一轮遗留的 P3-M04（`quant-ipc` 缺 tracing）在 P5 得到正面示范：`quant-features` 正确引入 `tracing`（debug/trace/warn 分级）。

问题清单（无阻断）：1 条继承自 P3/P4 的未修项（MSRV 归因错误，P5-M01）、3 条文档语义澄清项（P5-M02/M03/M04）、若干信息项。详见 §6。

## 3. 门禁实测矩阵（提交快照 `211faba` 上复跑）

| 门禁 | 官方声称（§9.5 / BENCH.md） | 本评审复测 | 一致 |
| --- | --- | --- | --- |
| `cargo fmt --all -- --check` | 通过 | 通过（exit 0） | ✓ |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 0 警告 | 通过（exit 0） | ✓ |
| `cargo test --workspace --no-fail-fast` | 338 passed, 0 failed | **338 passed, 0 failed**（P4 310 + quant-features 28） | ✓ |
| `cargo audit --file rust/Cargo.lock` | 0 漏洞、416 deps、1 条允许告警 | 0 漏洞、**416** deps（lock 计数实测吻合）、`chrono 0.4.46` unmaintained 允许告警 | ✓ |
| Criterion `feature_bench` 4 项 | trade ≈9.53 ms、book ≈857 µs（中位） | trade 9.553–9.582 ms（**+0.3%**）、book 864.9–867.3 µs（**+1.0%**），噪声范围内复现 | ✓ |
| CLI `examples/features.rs` | 13 事件 → 4 bar（binance 3 + hyperliquid 1） | stderr `{"events":13,"bars":4,"symbols":2,"interval":"1s"}`，stdout 4 行 bar JSON | ✓ |
| `maturin develop` + `pytest tests/test_rust_features.py` | 5 passed | 5 passed（重编 PyO3 后） | ✓ |
| `pytest tests/ -q -m "not live"` | 643 passed, 8 deselected | **643 passed, 8 deselected**（P4 基线 638 + 5 新增；含 PyO3 重编，无 parity 回退） | ✓ |
| `mypy .` | 883 errors / 94 files（基线持平） | **883 / 94**（checked 223 files） | ✓ |
| `mypy --strict stubs + tests/test_rust_features.py` | 0 错误 | Success（2 文件） | ✓ |
| `ruff check tests/test_rust_features.py` | 通过 | All checks passed | ✓ |

Python 基线（pytest 638→643 仅新增、mypy 883/94 不变）无回退；`tests/test_rust_features.py` 通过 ruff 与 strict mypy，未重演 P2 录制脚本破坏基线的问题。

## 4. 逐模块审查结论

### 4.1 特征数学（`math.rs`、`state.rs`）——全部与标准定义一致

- **OFI（Cont–Kukanov–Stoikov）**：`best_level_ofi`（`state.rs:519-554`）与 `side_level_ofi`（`:471-516`）的单侧公式逐分支核对标准定义正确：买价升 `+new_qty`/平 `new-old`/降 `-old_qty`；卖价降 `-new_qty`/平 `old-new`/升 `+old_qty`。未接受 delta（`DuplicateOrStale`/`RequiresSnapshot`）不贡献（`state.rs:217`），gap 后 `prev_levels=None` 使首笔 delta 贡献 0，与设计一致。
- **microprice**：`(ask*bid_qty + bid*ask_qty)/(bid_qty+ask_qty)`（`state.rs:259-264`）= 标准定义。
- **realized_vol**：bar 内相邻成交对数收益平方和开方（`:324-331` 收集、`:399-403` 开方），bar 首笔不计、price ≤0 跳过，符合声明口径。
- **slope**：OLS 充分统计量一次求解（`:336-345` 收集、`:404-415` 求解），公式 `(nΣxy-ΣxΣy)/(nΣxx-Σx²)` 正确，`n<2` 或分母 0 为 0。
- **funding_zscore**：总体方差（除以 n）、窗口 <3 或 σ=0 为 0（`state.rs:349-381`），`math.rs` 的 checked 实现无 panic 路径。
- **Pearson**（`math.rs:81-113`）：n<3 / 零方差为 0，结果 `clamp[-1,1]` 吸收末位舍入，实现干净。
- **liquidity_withdrawal**：快照重置 peak（不把正常快照当撤单）、gap 清空 peak、drawdown 只在 `peak>0` 时计算（`state.rs:280-298`），语义正确。
- **oi_delta**：`ensure_bar` 以 `last_oi`（上一 bar 末）初始化开盘 OI，首观测缺历史时取自身（delta=0）（`state.rs:146-166`、`:383-392`），与设计一致。

### 4.2 引擎与发射语义（`engine.rs`）

- **因果性**：`on_envelope`（`:90-166`）先 `close_due_bars(effective_ts)` 关闭所有 `window_close_ns <= ts` 的 bar，再处理事件——事件恰好落在 close 边界时属于下一 bar（左闭右开），正确。
- **确定性**：所有发射按 `(window_close_ns, symbol canonical)` 排序（`:388-393`）；`finish()` 幂等。
- **跨所特征**（`:296-344`）：leader 只用 `t-lag`（lag≥1）及更早 bar；close mark 只在 `>0` 时写入 `bar_closes`（`:266-278`），因此收益计算无需再防 0；`bar_closes` 保留 `window+lag+3` 条，`pair_samples` 截断到 window。跨 bar 样本按 `window_open_ns` 精确对齐，缺失即跳过。经推演：leader 的 close mark 写入顺序（BTreeMap 迭代序）不会导致样本错位——follower 收尾时需要的 leader close 都是更早 bar，早已落盘。
- **乱序拒绝**：effective ts 倒退返回 `OutOfOrderTimestamp` 且不改状态（`:93-105`），不做静默重排。

### 4.3 配置与周期（`config.rs`、`interval.rs`）

`validate()`（`config.rs:140-191`）覆盖 depth 1..=50、funding_window≥3、cross_venue_window≥3、lag∈[1,window)、leader≠follower、follower 去重、symbol 校验，与文档一一对应。`bucket_open_ns` 用 `rem_euclid` 对负时间戳也正确；`FromStr` 别名（`1sec`/`1000ms`）与非法标签报错均有测试。

### 4.4 PyO3 绑定与 Python 侧

- 错误映射（`quant-py/src/lib.rs:1951-1962`）与 DESIGN §7 表完全一致（InvalidConfig/Interval→ValueError、OutOfOrder→InvalidEventError、Arithmetic→QuantArithmeticError、Json→SerializationError、Event→既有映射）。
- `parse_sequence_policy`（`:1964-1977`）支持 P2 修复后新增的 `binance_legacy`，四种策略名大小写不敏感，未知值报错。
- `PyFeatureValues` 全部 Decimal 字段以**精确字符串**返回，`to_dict()` 同口径；`.pyi` 存根与实现一致（strict mypy 通过）。
- Python 测试 5 项覆盖 interval 暴露/解析、trade 精确值与三路一致性（online == `on_events_json` == `compute_features_batch_json`）、book 特征与 snapshot-only/symbol_policies 参数、fixture 流式==批量、错误路径与 `reset()`。

### 4.5 测试质量（`quant-features` 28 项）

- `feature_math.rs`（9）：精确值断言（OFI=2.0、microprice=100.425、z-score≈1.2247、跨所 lag 相关=1 等）+ gap 双路径（显式 `GapEvent` 与 delta `ApplyOutcome::Gap`）失效恢复 + stale delta 不贡献 + 9 档对齐不合成空 bar + serde roundtrip。
- `parity_and_lookahead.rs`（5）：9 档周期在线==离线、chunk 1/2/7/50、JSON 助手、前缀截断（含 `window_close_ns == cutoff` 的边界 bar 存在性断言）、未来扰动（含「扰动后未来 bar 必须改变」的测试敏感性验证）。
- `edge_cases.rs`（8）：8 种非法配置、乱序错误字段、畸形 payload、多 symbol 排序确定性、`reset()` 后接受更早时间戳且 CVD 清零。

### 4.6 `quant-orderbook::top_bids/top_asks`（`lib.rs:444-460`）

纯只读新增，直接迭代 BTreeMap best-first，无所有权/顺序风险；不影响既有 API。

## 5. 独立核验（官方声称之外）

1. **基准复现**：4 项 Criterion 与 BENCH.md 中位数差异 ≤2%（book ≈+1.0%、trade ≈+0.3%），在报告自述的 ±5% 波动内；在线与批量区间重叠的结论成立（无隐藏快路径）。
2. **audit 依赖计数**：lock 中 `name = ` 恰为 416，与 §9.5 表述一致（P4 415 +0，P5 未引入运行时新依赖）。
3. **OFI 公式逐分支比对**、microprice/OLS/方差/Pearson 公式与文献定义比对（见 §4.1）。
4. **发射确定性推演**：多 symbol 共享时钟时 `close_due_bars` 全量关闭后再写入新事件桶，任何 chunk 切分不改变输出（与 `chunked_feeds` 测试互证）。
5. **CI 缺口确认**：`.github/workflows/ci.yml` 确无 `quant-features` bench / `tests/test_rust_features.py` / maturin 步骤——与 P5-TODO-03 登记一致（诚实披露，非漂移）。

## 6. 分级问题清单

### P5-M01（中，继承自 P3/P4 未修）：MSRV 声明仍为假，且错误归因延续到 P5 文档

- **事实**：workspace `rust-version = "1.88"`（P4 起），但 `iceoryx2 0.11.0`（`quant-ipc` 非可选依赖，registry manifest 实证）硬性声明 `rust-version = "1.89"`——任何 1.85–1.88 工具链会直接拒绝构建。P3-M01/P4-M01 已两次报告，未闭环。
- **P5 的新增问题**：`docs/p5/TODO.md:13`（P5-TODO-04）仍把 1.88 归因「arrow/parquet/duckdb」，未提 iceoryx2 才是真正的下限；迁移计划 §9.5 同口径。错误归因会导致后续阶段继续在错误前提上做决策（例如误以为升级到 1.88 就能满足）。
- **影响**：CI 用 stable 工具链不受影响，不会红 CI；但声明本身可证伪。
- **建议**：`rust-version` 改为 `1.89`（或用 cargo 的 MSRV 检查工具链实测后定值），同步修正 P4/P5 TODO 与迁移计划的归因表述。

### P5-M02（低中）：book 特征的 carried-state 语义未在文档中明确

- **事实**：`build_values`（`state.rs:416-451`）中 `obi`/`depth_imbalance`/`microprice`/`spread`/`mid_price` 取自 `SymbolState.last_*` 字段——**本 bar 无任何 book 事件时沿用上一 bar 末值，且 `book_usable` 保持 true**。`last_trade_price` 在文档中明确标注 carried across bars（`values.rs:53`），book 特征没有对应标注。
- **影响**：DESIGN §2.1「bar 收盘时可用 book 的值」易被读成「仅当本 bar 有 book 事件才有效」；研究者可能误把「3 分钟没有簿更新的 1m bar 的 obi」当作过期值而非 carried 值（或反之）。
- **建议**：在 `values.rs` 字段 doc、crate README 特征表与 DESIGN §2.1 补一句「本 bar 无 book 事件时沿用最近可用值（carried），`book_usable` 反映最近簿状态」。这是纯文档澄清，不改行为。

### P5-M03（低中）：`best_level_ofi` 与 `multi_level_ofi` 在缺档场景的行为不一致且未声明

- **事实**：top-of-book OFI（`state.rs:519-527`）在 prev/current **任一侧缺 best bid/ask** 时整体返回 0；而 multi-level OFI（`:557-569`）对同样场景经 `side_level_ofi` 给出非零贡献（如 `(None, Some(new_bid))` 记 `+new_qty`，`(Some(old), None)` 记 `-old_qty`）。同一 delta 上两个特征对 best level 的处理可以不同。
- **影响**：两者都是公开 API 字段，使用者对比时可能困惑；这是保守 vs 完整口径的设计选择，但 DESIGN §2.1 只描述了各自公式，未说明该差异。
- **建议**：在 DESIGN §2.1 / README 补充说明（top-of-book OFI 在单侧缺档时按「不可判定」处理为 0；multi-level 按增/删量记账），或统一为后者口径（需同步测试与精确值断言，属行为变更，可放到 P6 前）。

### P5-M04（低，口径风险提示）：multi-level OFI 的 index 对齐在价格整体移动时级联错配

- **事实**：`multi_level_ofi` 按 `prev/current` 的 top-N **索引**对齐（DESIGN §2.1 已声明「对 index 0..depth_levels 对齐」）。当 best price 移动一格时，整条深度链的 index 价位全部变化，每个 index 都触发「新出现/撤光」记账，单条 delta 的 `multi_level_ofi` 可能系统性放大（与按价格 key 匹配的实现差异显著）。
- **影响**：不是实现 bug（声明的选择、有测试锁定），但对真实高频变价数据，`multi_level_ofi` 的数值解释需要谨慎；BENCH 的 book 流每条 delta 只动一档价格，未暴露该效应。
- **建议**：在 crate README「限制」中加一段说明；若 P7 研究需要，评估按价格匹配的变体（如 `multi_level_ofi_by_price`）作为并存特征。

### 信息项（I01–I05，无需动作或已登记）

- **I01**：`LevelSnapshot::from_book` 每条被接受 delta 全量分配两个 `Vec<OrderBookLevel>`（`state.rs:24`、`:202`）；book 路径 0.86 µs/事件已含此成本，量级足够，列为后续优化候选。
- **I02**：`ensure_bar` 用 `last_depth_total`（carried，可能来自很久之前的 bar）初始化 `peak_depth`（`state.rs:154-157`）；与 carried 语义一致，但若 bar 打开与上一簿事件间隔很长，回撤基数偏旧。与 P5-M02 一并澄清即可。
- **I03**：`close_due_bars` 每事件 O(symbols) 扫描（`engine.rs:226-237`）——P5-TODO-08 已登记，未变。
- **I04**：CI 接入缺口（bench / `test_rust_features.py` / maturin 步骤）——P5-TODO-03 已登记，与 P4-TODO-03 同批处理。
- **I05**：`PyFeatureEngine.on_events_json` 批量路径未释放 GIL、JSON 字符串入口开销——P5-TODO-14 已登记，范围决策。

## 7. 文档一致性

- `docs/p5/DESIGN.md`：14 类特征公式、9 档周期表、引擎 API、gap 状态机、PyO3 映射、已知限制——与源码逐一吻合（除 §6 提到的 M02/M03 澄清点外无偏差）。
- `docs/p5/BENCH.md`：环境、复现命令、4 项基准数字、CLI 输出、口径与限制——复测全部吻合，且诚实标注单机单次样本、未覆盖多 symbol/100ms 等。
- `docs/p5/TODO.md`：A 类 6 项（推送/合并/CI/MSRV/soak/落盘）+ B 类 12 项 + 前序遗留 C 类，登记完整诚实；唯一缺陷是 P5-TODO-04 的 MSRV 归因错误（P5-M01）。
- `docs/RUST_MIGRATION_PLAN.md` §5/§9.5：门禁表逐格数字与实测一致（含 338/643/883/416/CLI 摘要），关键实现决策 7 条与源码一致。
- `rust/README.md`、`rust/crates/quant-features/README.md`、`quant-py/README.md`：与实现一致，无 P2 时期的陈旧说法。
- `fixtures/p5/README.md`：对 P4 样例的排序/重编号来源说明准确（P4 文件确有跨日 trade 乱序问题，此处修复来源并说明原因）。

## 8. 提交前清单与 P6 前准入建议

推送前无需修复任何代码问题；建议按以下顺序处理：

1. **（可选，随下批提交）P5-M01**：`rust-version` 1.88→1.89 并修正 P4/P5 TODO 的归因——一行改动 + 三处文档。
2. **（建议随下批提交）P5-M02/M03**：两处文档澄清（values.rs doc + README/DESIGN 各一段）。
3. **推送**（P5-TODO-01，待你确认）：P3 `9481853` → P4 `217f4f1` → P5 `211faba` 三个提交一并推送 `feature/rust-quant-engine`（不碰 `main`）。注意并行会话正在开发 P6（`quant-backtest/` 已出现在工作区），推送时仅推已提交的三个 commit，勿把 P6 未提交改动混入。
4. **推送后观察**：远端 CI（stable 工具链）应全绿；P6 前准入条件（迁移计划 §5）已满足——P5 的离线/在线一致性与无 look-ahead 验收项均有强测试锁定，`oi_delta`/`funding_zscore` 的实时数据依赖（适配器未产出 OI）已在 P5-TODO-12 披露，不阻塞 P6。

## 9. 评审方法说明

- 所有门禁在提交快照上复跑，评审全程未修改源码、未执行 git 写操作；快照哈希在 Rust+Python 门禁完成后核验未变。
- 时序核验：并行会话 P6 首个文件改动（07:15:55）晚于全部门禁完成（07:13:18），评审基线无污染；P6 出现后的补充验证（strict mypy/ruff/lock 计数）不涉及 P6 修改的文件（`rust/Cargo.lock` 在评审结束时未变）。
- 与前几轮不同，本轮未发现「假绿」类问题：官方测试、基准、文档数字全部真实可复现。
