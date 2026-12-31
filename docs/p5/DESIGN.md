# P5 订单流特征引擎设计说明

> 范围：P5「订单流特征」交付——新 crate `quant-features` 提供 100ms–15min 固定 bar 上的 14 类微观结构 / 衍生品 / 跨所特征，严格事件时间增量计算、全程精确 `Decimal`（无浮点），离线批处理与在线增量结果逐字段一致、无 look-ahead，并经 PyO3 暴露给 Python。
> 本轮只做**离线内存特征计算**：不联网、不落盘、不接真实交易、不写入任何凭证。
> 实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.5 与 `docs/p5/BENCH.md`；待确认事项见 `docs/p5/TODO.md`；crate 级使用说明见 `rust/crates/quant-features/README.md`。

## 1. 交付物

| 路径 | 说明 |
| --- | --- |
| `rust/crates/quant-features` | 新增 crate：`FeatureInterval`（9 档）、`FeatureConfig`、`FeatureValues`/`FeatureBar`、`FeatureError`、`FeatureEngine`、`compute_batch`/`compute_batch_json`、`math.rs`（checked Decimal 运算）、`state.rs`（逐 symbol 状态机与 bar 累加器） |
| `rust/crates/quant-orderbook` | 新增 `L2OrderBook::top_bids(limit)` / `top_asks(limit)`（best-first，供多档 OFI/深度特征读取） |
| `rust/crates/quant-py` | PyO3 绑定：`PyFeatureInterval`/`PyFeatureValues`/`PyFeatureBar`/`PyFeatureEngine`、`compute_features_batch_json`、`feature_intervals` 及错误映射 |
| `stubs/crypto_quant_core.pyi` | 上述类的类型存根 |
| `tests/test_rust_features.py` | Python 侧精确值、在线/批量/Rust 助手一致性、fixture 回放、错误映射、`reset()` 共 5 项测试 |
| `fixtures/p5/sample_events.jsonl` | 13 条排序后的 JSONL 样例（由 P4 样例按 effective ts 排序并重编号 sequence 1..=13），覆盖全部 `MarketEvent` 变体与 2 个 venue |
| `rust/crates/quant-features/examples/features.rs` | CLI 示例：JSONL → 每 bar 一行紧凑 JSON + stderr 摘要 |
| `rust/crates/quant-features/benches/feature_bench.rs` | Criterion 基准 4 项（在线引擎 / 批处理 × trade 流 / book delta 流，1000 事件） |
| `docs/p5/{DESIGN,BENCH,TODO}.md` | 本设计、基准实测、待确认/后续事项 |
| `rust/crates/quant-features/README.md` | 特征定义表、语义、Rust/Python 用法、限制 |
| `docs/RUST_MIGRATION_PLAN.md` | 状态行、§5 P5 行、§9.5 P5 实测记录 |

workspace 仅新增 `quant-features` 成员；除 PyO3 绑定需要外无新运行时依赖（`quant-core`、`quant-events`、`quant-orderbook`、`rust_decimal`、`serde`/`serde_json`、`thiserror`、`tracing`；dev 依赖 `clap`、`criterion`）。

## 2. 特征定义与公式

所有数值字段为 `rust_decimal::Decimal`，`values.rs` 与 `state.rs` 不出现 `f64`；`ln`/`sqrt` 走 `rust_decimal::MathematicalOps` 并在 `math.rs` 包装为 checked 版本（域错误返回 `FeatureError::Arithmetic`）。约定：分母为 0 / 样本不足 / 数据不可用时对应特征取 `0`，不产生 `NaN`/`Inf`。

### 2.1 订单簿特征（bar 收盘快照口径 + bar 内累计口径）

| 字段 | 公式与口径 |
| --- | --- |
| `ofi` | Top-of-book Cont–Kukanov–Stoikov OFI，在 bar 内每次被接受的 delta 上按 prev→current 最优档计算并累加：买价上升 `+new_qty`、不变 `new_qty - old_qty`、下降 `-old_qty`；卖价下降 `-new_qty`、不变 `old_qty - new_qty`、上升 `+old_qty`；`ofi = bid + ask`。未接受（`DuplicateOrStale`/`RequiresSnapshot`）不贡献；`prev_levels` 缺失（gap/首快照后的首笔 delta 前）贡献 0 |
| `multi_level_ofi` | 对 index `0..depth_levels` 对齐的 bid/ask 逐档应用同一单侧公式再求和；一侧缺失该档时：买侧缺 new 记 `-old_qty`、new 出现记 `+new_qty`；卖侧相反。gap 后同样从 fresh snapshot 重建 baseline |
| `obi` | `(bid_qty - ask_qty) / (bid_qty + ask_qty)`，最优档、bar 收盘时可用 book 的值 |
| `depth_imbalance` | 对 top `depth_levels` 的买卖总量同式 |
| `microprice` | `(ask * bid_qty + bid * ask_qty) / (bid_qty + ask_qty)`，bar 收盘 |
| `spread` | `best_ask - best_bid`，bar 收盘 |
| `mid_price` | `(best_bid + best_ask) / 2`，bar 收盘（同时作为跨所 close mark 首选） |
| `liquidity_withdrawal` | top-`depth_levels` 买卖总深度在 bar 内相对 running peak 的最大回撤比例 `max((peak - depth) / peak)`；快照重置 peak（避免把正常快照当撤单），gap 暂停更新并清空 peak；无可用 book 时 0 |
| `book_usable` | 布尔上下文：bar 收盘时订单簿是否处于可用状态（非 gap、有完整快照且序列策略允许） |

不可用 book（gap 后未恢复、无快照、或 snapshot-only 策略未配置的 venue）时，`obi`/`depth_imbalance`/`microprice`/`spread`/`mid_price` 为 `0` 且 `book_usable=false`；gap 前已经累计进当前 bar 的 `ofi`/`multi_level_ofi` 作为历史流量保留（不追溯清除）。

### 2.2 成交特征（bar 内口径）

| 字段 | 公式与口径 |
| --- | --- |
| `cvd` | 会话级累计 `buy_volume - sell_volume`，跨 bar 延续，引擎重新创建或 `reset()` 时清零 |
| `cvd_delta` | 本 bar 有符号成交量 `buy_volume - sell_volume` |
| `trade_imbalance` | `(buy_volume - sell_volume) / (buy_volume + sell_volume)`，总成交量为 0 时为 0 |
| `realized_vol` | `sqrt(sum(ln(p_t / p_{t-1})^2))`，bar 内相邻成交价对数收益平方和开方（不年化；bar 内成交 < 2 为 0） |
| `slope` | bar 内成交价对「距 bar 开盘毫秒偏移」的 OLS 斜率（`price units / ms`）；用充分统计量 `n/Σx/Σy/Σxy/Σxx` 在收 bar 时一次求解，`n < 2` 或分母 0 时为 0 |
| `last_trade_price` | 最近成交价，跨 bar 沿用（无成交的 bar 继承上值） |
| `trade_count` / `volume` | bar 内成交笔数（`u64`）与总成交量 |

### 2.3 衍生品与跨所特征

| 字段 | 公式与口径 |
| --- | --- |
| `funding_zscore` | `(latest - mean) / population_stddev`，取最近 `funding_window`（默认 30，≥3）个 funding 观测；观测 < 3 或标准差为 0 时为 0；使用原始 funding 观测不做结算筛选 |
| `oi_delta` | bar 末 OI − bar 开盘 OI；bar 开盘 OI 取上一 bar 末 OI，无历史时取本 bar 首个 OI 观测（此时 delta=0）；缺 OI 数据时为 0 |
| `oi_delta_pct` | `oi_delta / oi_at_bar_open`，开盘 OI 为 0 或未知时 0 |
| `cross_venue_lead_lag` | 对配置的 `CrossVenuePair{leader, follower}`：leader 在 `t - lag` bar 的收益与 follower 在 `t` bar 收益的滚动 Pearson 相关（窗口 `cross_venue_window` 默认 20，`cross_venue_lag` 默认 1 且必须 `< window`）。收益 = `(close_t - close_{t-1}) / close_{t-1}`，bar close mark = `mid_price > 0 ? mid_price : last_trade_price`。仅 follower symbol 上非零；样本 < 3 或零方差为 0；结果 clamp 到 `[-1, 1]`。bar 按 `window_open_ns` 对齐匹配，缺失 bar 不 forward fill，缺任一端 close 的对跳过 |

注：`funding_zscore` 在每个 funding 事件到达时更新并沿用到后续 bar（bar 收盘取当前值）；单列 `oi_delta`/`oi_delta_pct` 为 bar 级增量。

## 3. 周期与 bar 对齐

| 标签 | ns | ms |
| --- | ---: | ---: |
| `100ms` | 100,000,000 | 100 |
| `250ms` | 250,000,000 | 250 |
| `500ms` | 500,000,000 | 500 |
| `1s` | 1,000,000,000 | 1,000 |
| `5s` | 5,000,000,000 | 5,000 |
| `15s` | 15,000,000,000 | 15,000 |
| `1m` | 60,000,000,000 | 60,000 |
| `5m` | 300,000,000,000 | 300,000 |
| `15m` | 900,000,000,000 | 900,000 |

- 枚举 `FeatureInterval` 的 serde 名称为上表标签；`FromStr` 额外接受 `1sec`/`1000ms` 别名，其余非法输入返回 `FeatureError::InvalidInterval`；`FeatureInterval::ALL`、`as_str()`、`duration_ns()`、`duration_ms()`、`bucket_open_ns(ts)`、`bucket_close_ns(ts)` 公开。
- bar 左闭右开 `[open_ns, close_ns)`，按 UTC epoch ns 向下取整对齐：`open_ns = floor(ts_ns / duration_ns) * duration_ns`，`close_ns = open_ns + duration_ns`。
- **不合成空 bar**：只有 bar 内至少收到一个 snapshot/delta/trade/funding/OI 事件的 symbol 才会打开并发射 bar；无事件的桶被跳过（`bench` 与测试中 `all_supported_intervals_align_windows_and_do_not_synthesize_empty_bars` 覆盖）。
- 事件时间：effective ts = `envelope.timestamps.exchange_ts_ns`（存在时）否则 `receive_ts_ns`；`processing_ts_ns`/`monotonic_ns` 不参与特征计算。

## 4. 引擎 API 与事件语义

```rust
pub struct FeatureConfig {
    pub interval: FeatureInterval,                  // 必填
    pub depth_levels: usize,                        // 默认 5，范围 1..=50
    pub funding_window: usize,                      // 默认 30，≥3
    pub cross_venue_window: usize,                  // 默认 20，≥3
    pub cross_venue_lag: usize,                     // 默认 1，≥1 且 < window
    pub cross_venue_pairs: Vec<CrossVenuePair>,     // leader -> follower，follower 不可重复
    pub sequence_policy: SequencePolicy,            // 默认 BinanceUsdm
    pub symbol_sequence_policies: BTreeMap<InstrumentId, SequencePolicy>, // 按 symbol 覆盖
}
```

`FeatureConfig::new(interval)` + builder（`with_depth_levels`/`with_funding_window`/`with_cross_venue_window`/`with_cross_venue_lag`/`with_cross_venue_pair`/`with_sequence_policy`/`with_symbol_sequence_policy`/`validate`）。`validate()` 拒绝：`depth_levels == 0 || > 50`、`funding_window < 3`、`cross_venue_window < 3`、`cross_venue_lag == 0 || >= cross_venue_window`、`leader == follower`、重复 follower；`FeatureEngine::new` 与 `compute_batch` 都会先校验并返回 `FeatureError::InvalidConfig`。

`FeatureEngine`：

| 方法 | 语义 |
| --- | --- |
| `new(config) -> Result<Self>` | 校验配置；记 `tracing::debug!` 初始化日志 |
| `config() -> &FeatureConfig` / `last_ts_ns() -> Option<i128>` | 当前配置 / 最近接受的 effective ts |
| `on_envelope(&EventEnvelope) -> Result<Vec<FeatureBar>>` | ① `envelope.validate()`；② effective ts 小于 `last_ts_ns` 返回 `OutOfOrderTimestamp{symbol,last_ns,received_ns}`（不修改状态）；③ 先 `close_due_bars(ts)` 关闭所有 `window_close_ns <= ts` 的打开 bar 并排序返回；④ 再按 payload 更新 symbol 状态并打开/续写新 bar |
| `on_envelopes(&[EventEnvelope]) -> Result<Vec<FeatureBar>>` | 顺序逐条处理并拼接（单条出错即停止并返回错误） |
| `on_envelope_json(&str)` / `on_envelopes_json(&str)` | JSON 解析后走上述路径（单对象 / 数组） |
| `finish() -> Result<Vec<FeatureBar>>` | flush 所有打开 bar（按 `(window_close_ns, symbol canonical)` 排序）；无打开 bar 时返回空向量，之后引擎仍可继续接收事件 |
| `reset()` | 清空 per-symbol 状态、跨所样本与 `last_ts_ns`，保留配置；此后可重新接受更早时间戳，CVD 会话清零 |

顶层函数：`compute_batch(&[EventEnvelope], FeatureConfig) -> Result<Vec<FeatureBar>>`（内部就是「新建引擎 → `on_envelopes` → `finish`」）、`compute_batch_json(json, config)`、`supported_intervals()`、`follower_symbols(config)`。

**发射顺序确定性**：每次 `on_envelope`/`finish` 返回的 bar 都按 `(window_close_ns 升序, symbol.canonical() 字典序)` 排序；多 symbol 共享同一时钟时先关闭到期 bar 再处理新事件，因此任何事件顺序切分（chunk）都不会改变输出。

### 4.1 payload 处理

| 事件 | 对特征的影响 |
| --- | --- |
| `OrderBookSnapshot` | 应用快照、重置 OFI 多档 baseline 与 liquidity-withdrawal peak，刷新 book 指标；book 可用时填 `prev_levels` |
| `OrderBookDelta` | 按 `ApplyOutcome::{Applied, DuplicateOrStale, RequiresSnapshot, Gap}`：`Applied` 计算并累加 top/multi-level OFI、刷新指标、更新 `prev_levels`；`DuplicateOrStale`/`RequiresSnapshot` 忽略且不贡献 OFI；`Gap` 调 `reset_book()` 并 `tracing::warn!` |
| `TradeTick` | 累加 `trade_count`/`volume`/买卖量/`cvd_delta`/会话 `cvd`、对数收益平方和、slope 充分统计量、`last_trade_price` |
| `FundingEvent` | 把 `funding_rate` 推入长度为 `funding_window` 的滑动窗口并重算 `funding_zscore` |
| `OpenInterest` | 记录 bar 开盘 OI（首观测缺历史时用本值）并更新 `last_oi` |
| `Gap` | 若该 symbol 已有状态，则 `reset_book()` + warn（book 类特征失效直到 fresh snapshot） |
| `ConnectionState` / `Candle` / `InstrumentMetadata` / `Liquidation` | P5 公式不消费，仅推进引擎时钟（仍可触发关闭到期 bar）；不产生静默丢弃：事件照常被校验/接受 |

## 5. 状态机与 gap 语义

每个 symbol 一份 `SymbolState`：

```
SymbolState {
  symbol, policy,
  book: L2OrderBook,                 // quant-orderbook，含序列校验
  prev_levels: Option<LevelSnapshot>,// top-depth 的 bid/ask 快照，OFI 的 prev
  book_usable: bool,
  last_obi/depth_imbalance/microprice/spread/mid/depth_total, last_trade_price,
  cvd_session,
  funding_history: VecDeque<Decimal>, funding_zscore,
  last_oi: Option<Decimal>,
  open_bar: Option<BarAccumulator>,
  bar_closes: BTreeMap<i128, Decimal>, // window_open_ns -> close mark，供跨所相关
}
```

```
          snapshot(usable)                delta(Applied)
  [失效] ─────────────────▶ [可用] ─────────────────────▶ [可用]（累计 OFI、刷新指标、更新 prev_levels）
     ▲                        │
     │ Gap / delta Gap /      │ reset_book()
     │ 显式 GapEvent          ▼
     └──────────────────── [失效: book_usable=false, book 指标=0, prev_levels=None, peak=None]
```

- gap 发生后：`book_usable=false`，`obi`/`depth_imbalance`/`microprice`/`spread`/`mid_price` 为 0，`prev_levels=None`，bar 内 `peak_depth=None`；直到下一张可用快照恢复。bar 内已累计的 OFI 不回滚。
- **snapshot-only venue（如 Hyperliquid）**：默认策略 `BinanceUsdm` 下无序列快照被视为不可用（`book_usable=false`）；需通过 `with_symbol_sequence_policy(symbol, SequencePolicy::HyperliquidSnapshotOnly)` 为对应 symbol 单独指定策略后，快照才可用（`RUST` 测试与 Python `symbol_policies` 参数均覆盖）。
- `BarAccumulator`（打开中的 bar）：`window_open_ns/close_ns`、`ofi`、`multi_level_ofi`、`peak_depth`/`max_withdrawal`、`cvd_delta`、`buy_volume`/`sell_volume`/`volume`/`trade_count`、`trade_last_price`、`sum_sq_log_returns`、slope 充分统计量（`slope_n/sx/sy/sxy/sxx`）、`oi_open`。`ensure_bar` 在无打开 bar 时以当前 `last_depth_total` 初始化 peak（book 可用时）并以 `last_oi` 初始化 `oi_open`。
- 跨所：每次 bar 收尾时把 close mark 写入 `bar_closes`（仅 `>0`），保留 `window + lag + 3` 条；随后计算该 follower 的 `cross_venue_lead_lag` 并压入 `pair_samples`（长度截断到 `window`）。`pair_samples` 与 `bar_closes` 在 `reset()` 时清空。

## 6. 离线一致性与无 look-ahead 保证

- **同一实现**：`compute_batch` 就是新建 `FeatureEngine` 后逐条 `on_envelope` + `finish`，不存在第二套批量实现；JSON 助手也复用同一路径。因此离线批量与在线增量在构造上同源。
- **测试锁定**（`tests/parity_and_lookahead.rs`，5 项）：
  - `online_incremental_matches_offline_batch_for_every_interval`：60 步合成流（leader Binance USDm 快照/增量交替 + trade + funding/OI，follower Hyperliquid snapshot-only 快照；186 事件）在全部 9 档 interval 下，逐条 feed（`on_envelope` + `finish`）与 `compute_batch` 的输出**逐字段完全相等**（`FeatureBar` PartialEq）。
  - `chunked_feeds_match_single_envelope_feed`：同一流按 chunk 1/2/7/50 分批调用 `on_envelopes` 与整条 feed 等价。
  - `json_helpers_match_typed_batch`：`on_envelope_json`/`on_envelopes_json`/`compute_batch_json` 与类型化 API 结果相等。
  - `no_lookahead_prefix_bars_match_full_stream`：截断 cutoff（BASE+5s）之前的数据流与完整流在 `window_close_ns <= cutoff` 的 bar 上逐字段相等。
  - `mutating_future_events_never_changes_past_bars`：把 cutoff（BASE+4s）之后的 snapshot/delta/trade/funding/OI 价格与数量全部缩放后，截止前已发射 bar 不变、截止后 bar 确实改变（同时证明测试敏感性）。
- **因果性**：bar 在 `close_ns` 被后续事件跨越时（或 `finish()` 时）才发射；其值只由窗口内及更早事件决定。跨所特征只使用 `t - lag`（`lag ≥ 1`）及更早的 leader bar，保证不使用同 bar 未来信息。
- **拒绝乱序而非静默重排**：effective ts 倒退返回 `OutOfOrderTimestamp`，不修改任何状态；乱序/回放缓冲（watermark）登记为 P5-TODO。

## 7. PyO3 绑定（`crypto_quant_core`）

| Python 对象 | 说明 |
| --- | --- |
| `PyFeatureInterval` | `parse(str)`、`all()`、`value`、`duration_ns`（int）、`duration_ms`（int）、`__str__`、`__repr__`；`eq` 比较；非法标签 `ValueError` |
| `PyFeatureValues` | 共 21 个字段：18 个 Decimal 字段（`ofi`…`last_trade_price`、`volume`）以**精确十进制字符串**返回（getter），`trade_count: int`、`book_usable: bool`；`to_dict()` 返回同名字段的普通 dict（字符串/整数/布尔） |
| `PyFeatureBar` | `symbol`（canonical 字符串）、`interval`（`PyFeatureInterval`）、`window_open_ns`/`window_close_ns`/`duration_ns`（int）、`values`（`PyFeatureValues`）、`to_dict()`（嵌套 dict，数值均为字符串/整数/布尔）、`__repr__` |
| `PyFeatureEngine` | `__init__(interval, *, depth_levels=5, funding_window=30, cross_venue_window=20, cross_venue_lag=1, cross_venue_pairs=None, symbol_policies=None)`；getter `interval`/`depth_levels`/`funding_window`/`cross_venue_window`/`cross_venue_lag`/`last_ts_ns`；方法 `on_event_json(str) -> list[PyFeatureBar]`、`on_events_json(str) -> list[PyFeatureBar]`、`finish() -> list[PyFeatureBar]`、`reset()` |
| `compute_features_batch_json(envelopes_json, interval, *, ...同配置参数) -> list[PyFeatureBar]` | 与 Rust `compute_batch_json` 等价 |
| `feature_intervals() -> list[str]` | 9 档标签按升序 |

- `cross_venue_pairs` 为 `[(leader_id, follower_id), ...]`；`symbol_policies` 为 `[(instrument_id, policy_name), ...]`，policy 名（大小写不敏感）：`binance_usdm`/`binance-usdm`、`binance_spot`/`binance-spot`、`hyperliquid_snapshot_only`/`hyperliquid-snapshot-only`/`snapshot_only`/`snapshot-only`、`binance_legacy`/`binance-legacy`/`legacy`；未知值 `ValueError`。
- 错误映射：`InvalidConfig`/`InvalidInterval` → `ValueError`；`OutOfOrderTimestamp` → `InvalidEventError`（`ValueError` 子类）；`Json` → `SerializationError`（`RuntimeError`）；`Arithmetic` → `QuantArithmeticError`（`ArithmeticError`）；`Event(e)` → 既有事件错误映射。
- `tests/test_rust_features.py`（5 passed）覆盖：interval 暴露与解析；trade 流精确值（`cvd=1.5`、`trade_imbalance=0.6`、`slope=-0.0001`、`realized_vol≈|ln(100.20/100.21)|`）及 online == `on_events_json` == `compute_features_batch_json`；book 特征与 snapshot-only/symbol_policies/cross_venue 参数；`fixtures/p5/sample_events.jsonl` 13 事件 → 4 bar 且流式==批量；错误路径与 `reset()`。

## 8. 错误处理与日志

`FeatureError`（`thiserror`，均实现 `std::error::Error`/`Display`，无 panic 路径）：

```rust
enum FeatureError {
    InvalidConfig(String),                                             // 配置校验失败
    InvalidInterval(String),                                           // 不支持的周期标签
    OutOfOrderTimestamp { symbol: String, last_ns: i128, received_ns: i128 },
    Arithmetic(String),                                                // checked 运算溢出/域错误
    Json(#[from] serde_json::Error),
    Event(#[from] QuantError),                                         // 事件校验/订单簿错误
}
```

- `on_envelope` 入口先做 `envelope.validate()`；领域校验失败通过 `QuantError` 上报；所有 Decimal 运算用 checked 版本（`math.rs`：`add/sub/mul/div/neg/ratio/checked_ln/checked_sqrt/pearson`），溢出/除零/负数开方等返回 `Arithmetic` 而非 panic；`unsafe_code = "forbid"`，无 `unwrap` 于生产路径。
- 日志（`tracing`，不写 stdout）：`debug!` 引擎初始化（interval/depth/funding_window/cross_venue_window/pairs 数）、`trace!` bar finalize、`warn!` delta 序列 gap 与显式 `GapEvent` 的 book 失效；CLI 示例把摘要写 stderr、bar JSON 写 stdout，错误打印 `features error: ...` 并以 `ExitCode::FAILURE` 退出。

## 9. CLI 示例

`examples/features.rs`（clap）：`--input <jsonl>`（必填）、`--interval <str=1s>`、`--depth-levels 5`、`--funding-window 30`、`--cross-venue-window 20`、`--cross-venue-lag 1`（示例不配置跨所 pair，跨所相关在库测试/Python 中使用）。每 bar 输出一行紧凑 `FeatureBar` JSON（stdout），结束时 stderr 输出 `{"events":N,"bars":M,"symbols":K,"interval":"1s"}`；任一错误（含第几行）打印 `features error: ...` 并以 `ExitCode::FAILURE` 退出。

## 10. 已知限制（详见 `docs/p5/TODO.md`）

- 事件 effective ts 必须全局非递减；不做乱序/水位线缓冲与重放排序。
- 跨所 lead-lag 要求 `lag ≥ 1`（不支持同 bar 领先），且需要至少 3 对同步 bar；缺失 bar 跳过而非填充。
- `realized_vol` 为 bar 内已实现波动（非年化）；`slope` 以毫秒为时间分辨率（亚毫秒成交落同一 x）。
- 单引擎单写者、纯内存状态；特征落盘 / `quant-storage` 集成、多引擎并发、长时 soak 未做。
- `funding_zscore` 用总体标准差与原始 funding 观测；`oi_delta` 依赖上游适配器产出的 OI 事件（当前适配器尚未产出，见 P4-TODO-07）。
- 尚未把 `quant-features` 的 CI job / bench 纳入 `.github/workflows/ci.yml`（与 P4 一并登记）。
