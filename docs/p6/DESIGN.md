# P6 事件驱动回测引擎设计（`quant-backtest`）

> 本文档记录 P6「事件驱动回测」的交付范围、架构与语义、撮合/资金费率/保证金模型、指标与可复现哈希定义、与 Python `backtest/` 基线的逐字段对照结论，以及 §8 要求的「自研最小事件循环 vs NautilusTrader / HftBacktest」书面对比。
> 实测结果见 `docs/p6/BENCH.md`，待确认/后续事项见 `docs/p6/TODO.md`，验收总表见 `docs/RUST_MIGRATION_PLAN.md` §9.6。

## 0. 安全边界与结论先行

- **离线模拟与会计工具**：`quant-backtest` 只消费版本化 `EventEnvelope` 事件流并输出确定性 `BacktestResult`；不连接任何交易所、不读取凭证、不提交真实订单、不触碰真实资金。`#![forbid(unsafe_code)]`。
- **不宣称策略盈利能力**：引擎输出的是给定输入、给定成本/成交假设下的历史模拟统计；不构成任何策略「有效/可盈利」的结论，也不做样本外/未来收益推断。文档与代码注释均保持该措辞。
- **不静默丢事件**：乱序事件显式报错；盘口缺口/失效、策略异常、无法成交的订单均以 warning 或审计报告（`OrderReport`）记录；每笔策略订单都有终态报告。
- **确定性**：同一场景无论一次喂入、分块喂入还是重复运行，`BacktestResult` 与 128-bit `replay_hash` 完全一致（测试锁定）。
- **§8 结论（详见 §8）**：本轮自研最小事件循环（`quant-backtest` 运行时仅依赖 workspace 既有 `quant-core`/`quant-events`/`quant-orderbook` + `rust_decimal`/`serde`/`thiserror`/`tracing`，无新增第三方运行时依赖），比集成 NautilusTrader / HftBacktest 更契合现有事件契约与精确十进制会计语义，成本更低；后续如 P7 需要真实历史 L2 深度撮合/多策略组合，再基于触发条件重新评估。

## 1. 交付物

| 交付物 | 说明 |
| --- | --- |
| `rust/crates/quant-backtest/` | 新 crate：引擎、配置、类型、场景加载、指标、回放哈希、错误处理 |
| `src/engine.rs` | `BacktestEngine`：事件循环、时钟/延迟、撮合、资金费率、保证金/强平、审计报告 |
| `src/config.rs` | `BacktestConfig`、`AccountingMode`、`FeeSchedule`、`SlippageConfig`、`RiskLimits` 与校验 |
| `src/types.rs` | `OrderRequest`、`StrategyAction`、`OrderReport`、`Fill`、`EquityPoint`、`PositionSnapshot`、`BacktestResult` |
| `src/strategy.rs` | `Strategy` trait、`MarketView`/`PortfolioView`/`BookView`、`ScriptedTargetStrategy`/`ScriptedOrderStrategy`、`StrategySpec` |
| `src/metrics.rs` | `BacktestMetrics`（7 项 Python 兼容指标 + 精确 PnL/成本/活动归因字段） |
| `src/hash.rs` | 128-bit FNV-1a `compute_replay_hash`（domain tag `quant-backtest-v1`） |
| `src/scenario.rs` | `Scenario` JSON、`events.jsonl` 加载与 `run_scenario` 辅助 |
| `src/error.rs` | `BacktestError`（`InvalidConfig`/`OutOfOrderTimestamp`/`MissingContract`/`Arithmetic`/`Event`/`Json`/`InvalidScenario`） |
| `examples/backtest.rs` | CLI：`--scenario/--events/--output/--expect-hash`，结果 JSON + stderr 摘要 |
| `benches/backtest_bench.rs` | 4 项 Criterion 基准（noop 事件循环、市价单、限价触碰、盘口撮合） |
| `tests/` | `accounting_funding` (10)、`execution_microstructure` (15)、`determinism_and_interop` (9)、`fixture_golden` (1) + lib 单测 8 = **43** |
| `fixtures/p6/` | `scenario.json` + `events.jsonl` + 两个分块文件 + `golden_result.json` + `README.md` |
| `tests/test_rust_backtest_interop.py` | Python `backtest/` 基线与 Rust CLI 对照（4 passed） |
| `README.md` | crate 级 API/语义/限制/复现说明 |
| `docs/p6/{DESIGN,BENCH,TODO}.md` | 本文件、实测报告、开放 TODO |

未做（登记 TODO）：PyO3 绑定、Parquet 历史数据读入、真实策略/特征接入、多策略组合、Margin 模式完整交易所规则、CI 接入、远端推送/合并。

## 2. 模块与状态模型

```
quant-core (InstrumentId, ContractSpec, PrecisionSpec, OrderSide/Type/TIF/Status, Price/Quantity)
quant-events (EventEnvelope, MarketEvent 10 变体, Candle, TradeTick, FundingEvent, L2 事件...)
quant-orderbook (L2OrderBook, SequencePolicy, ApplyOutcome)
        │
        ▼
quant-backtest
  config ── BacktestConfig (serde default)
  types  ── OrderRequest / StrategyAction / OrderReport / Fill / EquityPoint / PositionSnapshot / BacktestResult
  engine ── BacktestEngine
  strategy ── Strategy trait + ScriptedTarget/ScriptedOrder + StrategySpec
  metrics ── compute_metrics
  hash   ── compute_replay_hash
  scenario ── Scenario / JSONL
```

`BacktestEngine` 内部状态（全部 `BTreeMap` 保证确定性遍历顺序）：

- `markets: BTreeMap<canonical_symbol, SymbolMarket>`：`last_price`、`last_candle`、`last_trade`、`last_funding_rate`、`funding_history: Vec<(ms, Decimal)>`、`last_funding_ts_ms: Option<i64>`、`book: Option<L2OrderBook>`、`book_view: Option<BookView>`（最多 25 档，`usable = book.is_usable()`）。
- `positions: BTreeMap<canonical_symbol, PositionState>`：`quantity`、`entry_price`、`realized_pnl`。
- `working: BTreeMap<order_id, WorkingOrder>`：挂单（含 `queue_ahead`、`expire_at_ns`、`arrive_at_ns`、`arrived`）。
- `orders: Vec<OrderReport>`、`fills: Vec<Fill>`、`equity_curve: Vec<EquityPoint>`、`warnings: Vec<String>`。
- 计数器：`next_order_id`（从 1）、`next_fill_id`（从 1）、`events_processed`、`strategy_invocations`、`clock_ns: Option<i128>`。

Mark price 优先级：`last_price`（最新 candle close / trade / liquidation 价）→ 可用盘口 mid；两者皆无则无 mark（市价单拒单、权益按 entry 计）。

## 3. 确定性时钟与事件处理顺序

### 3.1 时钟

- 每事件 canonical 时间戳：candle 取 `close_time`；gap 取 `detected_at`；其他 payload 取 `timestamps().exchange_ts_ns`，否则取 envelope `receive_ts_ns`；再叠加 `config.venue_clock_offset_ns[venue]`（`canonical_ns = venue_ts_ns + offset_ns`）。
- 事件必须按 canonical 时间非递减到达；否则返回 `BacktestError::OutOfOrderTimestamp { symbol, last_ns, received_ns }` 且不改任何状态。同时间戳事件允许。
- 所有定时动作（订单到达、TTL 过期）与资金费率边界都由事件时间推进，不使用系统时钟；`clock_ns` 记录最后处理的事件时间。
- 延迟按 `symbol_latency_ms > venue_latency_ms > latency_ms` 解析；订单 `submitted_at_ns = ts`，`arrived_at_ns = ts + latency*1_000_000`；到达时使用当时已存在的市场状态（无盘口则用最新 mark）。
- 跨所对齐：每个 venue 可独立配置延迟与时钟偏移（如 Binance 0 延迟、Bybit 延迟 1h + 偏移 +1000ms），两条腿的到达/成交时间各自推进；订单请求与成交带 `pair_id` 以便审计双腿。

### 3.2 单事件处理顺序（`process_envelope`）

1. `envelope.validate()`；按 payload symbol 查合约（缺失 → `MissingContract`）。
2. 计算 canonical ts；`ts < last_ts` → `OutOfOrderTimestamp`。
3. `process_due(ts, exact=false)`：触发严格早于 `ts` 的订单到达与 TTL 过期。
4. `apply_payload`：更新市场状态（见 §3.3）。
5. 若合约为永续且 `funding_enabled`，用**更新后**的 mark 结算落在 `(prev_ts, ts]` 内的 UTC 对齐资金费率边界。
6. 市场数据触发挂单成交：Candle → `trigger_candle_fills`；TradeTick → `trigger_trade_fills`；OrderBookSnapshot / OrderBookDelta（仅 `Applied`）→ `trigger_book_fills`。
7. `process_due(ts, exact=true)`：触发恰好 `ts` 到期的定时器。
8. Margin 模式：`check_liquidation(ts)`。
9. 仅对带 symbol 的 payload 调用策略（返回 `StrategyAction` 列表）；策略返回 `Err(msg)` 记录 warning `strategy {name} raised an error at {ts_ns} ns: {msg}` 并继续，不中断回测。`Target` 动作按当前仓位求 delta，`|delta| <= min_delta_quantity` 跳过，否则转为市价单。
10. `process_due(ts, exact=true)`（吞吐 0 延迟订单的到达）；再次 `check_liquidation`；追加一个权益点（`ts_ns = ts`）；`events_processed += 1`。

### 3.3 `apply_payload` 语义

- **Candle**：额外校验（OHLC 为正、`high >= max(open, close)`、`low <= min(open, close)`、`volume >= 0`，不合法返回 `BacktestError::Event`），更新 `last_price = close`；存储 `last_candle` 供限价触碰判断。
- **TradeTick**：价格/数量必须为正，`last_price = price`，存 `last_trade`。
- **FundingEvent**：按 `floor_ms(ts)` 追加到该 symbol 的 `funding_history`，更新 `last_funding_rate`。
- **OrderBookSnapshot**：按 `sequence_policy_for(symbol)` 新建/应用 `L2OrderBook`，刷新 `BookView`。
- **OrderBookDelta**：`apply_delta`；`Applied`/`DuplicateOrStale` 记 debug；`RequiresSnapshot` → warning（`snapshot required`）；`Gap(gap)` → warning（`order book gap ... expected_sequence=.. received_sequence=.. missing_count=..`）并保持 book 失效直到新 snapshot。
- **Gap 事件**：重建/作废该 symbol 盘口，`book_view.usable = false`，warning（`sequence gap reported ... order book invalidated`）。
- **Liquidation**：`last_price = price`；其余事件仅做校验与日志。

## 4. 订单生命周期与撮合模型

### 4.1 请求校验与拒单（`RejectReason`，snake_case）

订单按决策内顺序分配递增 `order_id`；以下任一失败立即生成 `OrderReport { status: Rejected, reject_reason, reject_detail, completed_at_ns: Some(ts), fill_count: 0 }`，不丢弃、不静默：

| 顺序 | 条件 | `RejectReason` |
| --- | --- | --- |
| 1 | 未注册合约 | `unknown_contract` |
| 2 | quantity <= 0；limit 无正价格；limit 取整后 <= 0；市价单无参考 mark | `invalid_order` |
| 3 | quantity 向下取整到 quantity step 后 <= 0 | `quantity_rounds_to_zero` |
| 4 | `validate_notional(reference_price, rounded_qty)` 不通过（LIMIT 参考价=取整后限价，MARKET 参考价=mark 经 `round_half_up`） | `min_notional` |
| 5 | 决策级风控整批拒绝（见 §4.2） | `trading_halted` / `daily_loss_limit` / `max_orders_per_decision` / `max_order_notional` / `max_total_notional` |
| 6 | `reduce_only` 且当前空仓或同向加仓 | `reduce_only`（超量反向单截断到 `|position|`） |
| 7 | Margin 模式初始保证金不足（新增名义所需保证金 > `equity - margin_used`） | `insufficient_margin` |
| 8 | FOK 限价单可立即成交总量不足 | `fok_unfillable` |

通过校验的订单生成 `OrderReport { status: New, client_order_id: 默认 "bt-{order_id}", submitted_at_ns, arrived_at_ns: Some(ts + latency_ms_for(symbol)*1e6) }` 并进入 `working`。

### 4.2 决策级风控（对齐 Python `DashboardRiskGate`）

对同一策略决策产生的候选订单批次按序检查，任一触发则**整批拒绝**（每单都留下 Rejected 报告）：

1. `trading_halted == true` → `trading_halted`；
2. 累计 `realized_pnl + unrealized_pnl <= -daily_loss_limit`（基于撮合前状态；回测中是累计亏损轨）→ `daily_loss_limit`；
3. 候选数 > `max_orders_per_decision` → `max_orders_per_decision`；
4. 任一单 `|rounded_qty * reference_price| > max_order_notional` → `max_order_notional`；
5. 批次合计名义 > `max_total_notional_per_decision` → `max_total_notional`。

默认值沿用 Python：`max_order_notional=2000`、`max_total_notional_per_decision=10000`、`daily_loss_limit=1000`、`max_orders_per_decision=20`、`trading_halted=false`。

### 4.3 市价单

- 有可用盘口：按对侧档位逐档吃单（买单吃 asks、卖单吃 bids），每档一个 taker 成交（价=档位价，`is_maker=false`），允许跨多档/部分成交；walk 使用 `L2OrderBook` 全部档位（策略可见视图限制 25 档）。
- 无可用盘口：以 mark 价为参考加 `fallback_slippage_bps` 逆向滑点（买 `ref + bps_of(ref,bps)`、卖 `ref - bps_of(ref,bps)`，其中 `bps_of = value * bps / 10000`，与 Python `FixedBpsSlippageModel` 一致且同运算顺序）；无 mark → `Rejected(InvalidOrder)`。
- 剩余未成交部分：Market GTC → `Canceled(InsufficientLiquidity)`；Limit IOC → `Canceled(IocRemainder)`；FOK 在到达阶段若可成交总量不足直接 `Rejected(FokUnfillable)` 且不产生任何 fill。

### 4.4 限价单

- 限价方向取整：BUY `round_down`、SELL `round_up`（向保守方向）。
- **可立即跨越盘口**：买单价 >= best ask（卖单价 <= best bid）时先按对侧可跨越档位 taker 成交（多档切片），成交价=档位价；剩余部分按 TIF 处理（GTC 挂单、IOC 取消、FOK 不足则整单拒绝且不成交——FOK 的判定在切分前预计算可成交总量）。
- **无盘口可跨越**：
  - 若 `allow_candle_range_fills=true`（默认）且当前（或后续）K 线区间 `low <= limit <= high`：视为触及。若该 symbol 盘口可用且同侧同价档有可见量，则先记 `queue_ahead = own_level_qty`，本 bar 成交量 `volume <= queue_ahead` 时仅扣减队列位置不成交；否则清空队列并将剩余量以 limit 价 maker 成交。无盘口时 `queue_ahead = 0`，全部按 limit 价 maker 成交。
  - 若设置 `allow_candle_range_fills=false`：限价单只由盘口/逐笔成交触发（严格 tape 模式）。
- **挂单队列位置模型**：每笔挂单维护 `queue_ahead`（同侧同价档在前的数量）。
  - K 线触碰：`volume <= queue_ahead` → `queue_ahead -= volume`，不成交；否则队列清零并以 limit 价成交剩余量（maker）。
  - TradeTick：卖单在 `trade_price <= limit`（买单在 `trade_price >= limit`）时先以 `trade_quantity` 消耗 `queue_ahead`，余量按 `min(remaining, available)` 以 limit 价 maker 成交（可跨多次 print 部分成交）。
  - 盘口更新：Snapshot 重置 `queue_ahead = own_level_qty`；Delta(Applied) 取 `min(queue_ahead, own_level_qty)`；当对侧最优价可跨越限价时，用同侧对价档可用量先耗队列再以 limit 价 maker 成交 `min(remaining, available)`（部分成交后继续挂单）。
- **TTL**：`order_ttl_ms` 设置时，挂单在 `arrived_at_ns + ttl_ms*1e6` 处若仍 `remaining > 0` 则到期，`status=Expired, cancel_reason=TtlExpired, completed_at_ns=due_ns`。
- **回测结束**：`finish()` 将仍工作的订单置 `Canceled(BacktestEnd)`，`completed_at_ns = 最后时钟`。

### 4.5 成交记账（与 Python 一致）

`apply_fill_to_position`（逐字对齐 `backtest/engine.py::_apply_fill_to_position`）：

- 空仓或同向加仓：加权平均 `entry = (entry*qty + fill_price*signed_delta) / new_qty`，无已实现盈亏；
- 反向减仓：`realized = reduce_qty * direction * (fill_price - entry) * multiplier`，剩余仓位保持原 entry；
- 反向翻转：先对原仓位计 realized，剩余量以 `fill_price` 开新方向仓；全平时 `entry = 0`。

每笔成交：

- `fee = quantity * price * fee_rate * multiplier`（`is_maker` 选 maker/taker 费率；强平用 `liquidation_fee_rate`）；
- `signed_delta = +qty`（买）或 `-qty`（卖）；
- **Cash 模式**：`cash -= signed_delta * fill_price * multiplier + fee`；
- **Margin 模式（永续）**：`cash += realized_pnl - fee`（全名义不进入现金，权益通过未实现盈亏盯市），spot 仓位仍按 Cash 模式；
- 记录 `Fill { fill_id, kind=Trade, order_id, pair_id, ts_ns, side, quantity, price, fee, realized_pnl, is_maker, submitted_at_ns, arrived_at_ns }`；
- 更新 `OrderReport`：`filled_quantity`、`average_fill_price = notional_filled / filled_qty`、`fill_count += 1`；`remaining == 0` → `Filled`，否则 `PartiallyFilled`。

权益：`equity = cash + spot_value + perp_unrealized`（Cash 模式等价 `cash + Σ qty*mark*multiplier`）；每个事件结束记录 `EquityPoint { ts_ns, equity, cash, unrealized_pnl, margin_used }`。

### 4.6 资金费率

- 仅永续合约且 `funding_enabled=true`；`interval_ms = interval_hours * 3_600_000`。
- 每个 symbol 维持 `last_funding_ts_ms`（首次出现事件时只建立基线，不追溯结算）；事件处理时结算 `(prev_ms, now_ms]` 内所有 interval 的整数倍边界（单步上限 `MAX_FUNDING_BOUNDARIES_PER_STEP = 100_000`，超出返回 `Arithmetic` 错误而非静默截断）。
- 费率：取该 symbol `funding_history` 中 `timestamp_ms <= boundary_ms` 的最后一条 `FundingEvent` 费率；不存在则用 `assumed_funding_rate`；再按合约 `funding_rate_cap` 截断 `max(-cap, min(cap, rate))`。
- 金额：`payment = position_qty * mark * multiplier * rate`（正数=多头支付，现金减少）；无持仓或无 mark 时不产生 fill。
- 结算：`cash -= payment; pos.realized_pnl -= payment`；生成 `Fill { kind=Funding, order_id=None, ts_ns=boundary_ms*1e6, side=None, quantity=|pos_qty|, price=mark, realized_pnl=-payment, fee=0, is_maker=false }`。
- 资金费不计入交易胜率/盈亏比/`num_trades`（与 Python `closing_pnls` 一致），单独汇总为 `total_funding_pnl`。

### 4.7 保证金模式（`accounting = "margin"`，仅永续）

- 配置 `leverage` 必须 `> 0` 且不超过每个永续合约的 `max_leverage`（校验失败 `InvalidConfig`）。
- 初始保证金准入：新增名义 `additional_qty * reference_price * multiplier / leverage` 所需保证金不得超过 `equity - margin_used`，否则 `Rejected(InsufficientMargin)`。
- `margin_used = Σ perp |qty| * mark * multiplier / leverage`；`equity = cash + spot_value + perp_unrealized`；`available_margin = equity - margin_used`（展示给策略的 `PortfolioView`）。
- 强平：处理事件后若 `equity < total_maintenance`（`total_maintenance = Σ perp |qty| * mark * multiplier * maintenance_margin_rate`），循环逐个强平：
  - 撤销该 symbol 所有工作单（`Canceled(Liquidated)`）；
  - 以 mark 价反向平掉全部仓位（`apply_fill_to_position`），`fee = qty * mark * multiplier * liquidation_fee_rate`，`cash = cash + realized - fee`；
  - 生成 `Fill { kind=Liquidation, order_id=None, side=平仓方向, quantity, price=mark, fee, realized_pnl=realized, reason=Some("liquidation: account equity {equity} below maintenance margin {total_maintenance}") }`；
  - 循环直至无永续持仓或满足维持保证金。
- 简化声明：资金费在 Margin 模式下仍只调整现金（不直接改变保证金要求）；无跨仓保证金池、分层维持保证金、强平价估算、ADL/保险基金、部分强平；合约维护保证金/强平费率来自 `ContractSpec` 占位参数（`RiskParamSource::Placeholder`）。

## 5. 指标与可复现哈希

### 5.1 `BacktestMetrics`

前 7 项与 Python `backtest.metrics.BacktestMetrics` 同公式、同 `None` 语义：

- `total_return_pct`：`(last_equity - first_equity) / first_equity * 100`；点数 < 2 或首点 0 → `0`；
- `max_drawdown_pct`：运行峰值到谷值的最大回撤百分比（正数）；
- `sharpe_ratio`：点数 < 3 → `None`；逐 bar 收益 `(cur - prev) / prev - risk_free_rate_per_bar`（`prev == 0` 跳过），收益 < 2 → `None`；样本方差（`/(n-1)`）标准差为 0 → `None`；`per_bar * sqrt(bars_per_year)`（可选年化）；用 f64 计算后转回 `Decimal`（`value.to_string()` 解析，与 Python `Decimal(str(float))` 一致）；
- `win_rate_pct`：`closing_pnls`（Trade 或 Liquidation 且 `realized_pnl != 0`）中 `> 0` 的占比 * 100；无 → `None`；
- `profit_factor`：`gross_profit / |gross_loss|`；无亏损 → `None`；
- `num_trades = closing_pnls.len()`；
- `num_bars = equity_curve.len()`（每个事件一个点）。

扩展归因字段：`initial_cash`、`final_equity`、`net_pnl`、`gross_profit`、`gross_loss`、`total_fees`（交易费+强平费）、`total_funding_pnl`、`peak_equity`、`max_drawdown_abs`、`num_fills`、`num_trade_fills`、`num_funding_settlements`、`num_liquidations`、`num_orders`、`num_rejected_orders`、`num_canceled_orders`、`total_traded_quantity`、`total_traded_notional`、`order_status_counts`、`fill_kind_counts`。

### 5.2 Replay hash

- 算法：128-bit FNV-1a（offset `0x6c62_272e_07bb_0142_62b8_2175_6295_c58d`，prime `0x0000_0000_0100_0000_0000_0000_0000_013b`），输出 32 位小写 hex。
- 域标签：先写入 `"quant-backtest-v1"`；随后按固定顺序写入 `initial_cash`、`final_cash`、`final_equity`、`events_processed`、`strategy_invocations`、全部 fills（按产生顺序）、全部 orders（按 `order_id`）、全部 final_positions（按 canonical 排序）、全部 equity_curve、metrics **所有字段**（含 `BTreeMap` 计数按 key 排序）、以及 warnings。
- `Decimal` 统一 `normalize().to_string()` 后写入；`Option` 有单字节 presence 标记；所有整数小端编码。
- 不变量：同一场景一次喂入/分块喂入/重复运行哈希完全相同；任何影响输出的输入变化都会改变哈希；`--expect-hash` 不匹配时 example 返回失败退出码。

## 6. 与 Python `backtest/` 基线对照

### 6.1 对照方式

`tests/test_rust_backtest_interop.py` 构造语义对齐的场景（candle-only 事件流、同一合约规格、同一费用/滑点/风控、同一脚本化订单），分别运行 Python `backtest.engine.BacktestEngine` 与 Rust example（调试二进制，缺失时自动 `cargo build`），逐字段比较：

| 场景 | 覆盖点 | 对照结果 |
| --- | --- | --- |
| Spot 执行（10 bar） | 市价滑点、限价方向取整与触碰 maker、未触及限价（Python 拒绝 / Rust 挂单后 backtest_end 取消）、reduce-only 拒单与超量截断、quantity 取整为 0、min_notional、max_order_notional、开空、Sharpe 年化、`--events` JSONL + `--expect-hash` 复跑一致 | `final_cash`/`final_equity`/逐笔 fill（价、费、realized、maker、side、ts）/权益曲线（时间戳+权益）/最终仓位（qty、entry、realized、unrealized）/`num_trades`/`num_bars`/`win_rate_pct` 全部**精确相等**；`total_return_pct`/`max_drawdown_pct`/`profit_factor` 相对误差 ≤ 1e-25（容差 1e-20）；`sharpe_ratio` 相对误差 ≤ 8e-13（容差 1e-9） |
| 永续资金费率（5 bar） | multiplier=10、UTC 对齐 8h 边界（08:00/16:00/24:00）、assumed rate 0.0001、cap 0.0005、多头支付/空头收取、maker 限价翻转仓、reduce-only 平仓、平仓后跨边界不结算 | 3 笔 trade + 2 笔 funding 的金额/时间戳/方向与 Python 完全一致：funding realized `-0.21`（2 张 @105）与 `+0.11`（1 张 @110），`total_funding_pnl=-0.1`，其余同左 |
| 日亏损轨（3 bar） | 浮亏 -10 触发 `daily_loss_limit=5`，第二笔买单被拒 | 订单状态 `FILLED`/`REJECTED(daily_loss_limit)`；Python 记录 1 笔 rejected fill（reason 含「当日盈亏」）；cash/equity/权益曲线精确相等 |
| 熔断开关（1 bar） | `trading_halted=true` | 两引擎均拒绝，cash 不变、权益曲线一致；Rust `rejected(trading_halted)`，Python rejected fill 含「kill switch」 |

Python 测试 647 passed（原 643 + 新增 4）；Rust 全 workspace 381 passed（原 338 + 新增 43）。

### 6.2 已解释差异（非缺陷）

1. **限价单未触及**：Python 在单根 K 线上判断，未触及即记 rejected fill；Rust 默认挂单等待后续 K 线/逐笔/盘口触发（`allow_candle_range_fills=true`），回测结束仍未成交则 `Canceled(backtest_end)`。场景 A 中 @93 限价单即为此差异；可通过 `allow_candle_range_fills=false` 关闭 K 线触碰模型。
2. **拒单表示**：Python 把各类拒单混入 `fills`（`rejected=true` + `rejection_reason`）；Rust 将拒单/撤单/过期独立为 `OrderReport`（`status` + `reject_reason`/`cancel_reason`/`reject_detail`），保证每单可审计且 `fills` 只含真实成交。
3. **额外事件类型**：Python 引擎只消费 candle；Rust 按 `EventEnvelope` 处理 trade/funding/book/liquidation 等全部事件，并为每个事件记录权益点，因此当场景包含非 candle 事件时 `num_bars` 会大于 candle 数量、Sharpe 样本数不同；对照场景仅使用 candle（资金费率用 `assumed_funding_rate` 提供），保证 `num_bars` 可比。
4. **Decimal 比率末位**：`total_return_pct`/`max_drawdown_pct`/`profit_factor` 是 28 位有效数字的 Decimal 除法，`rust_decimal` 与 Python `Decimal` 上下文在末 1–4 位可能不同（观测相对误差 ≤ 1e-25），经济含义无差异；逐笔现金/费用/PnL/仓位/权益为精确相等。
5. **Sharpe 浮点顺序**：Python 先做精确 Decimal 除法再转 float 相减；Rust 先转 f64 再相减/相除，最多相差数个 float ulp（观测相对误差 ≤ 1e-12），测试以 1e-9 相对容差断言并在设计文档与测试 docstring 声明。
6. **Python 没有的能力**：盘口撮合、队列位置、部分成交、延迟/TTL、跨所双腿、Margin 模式与强平、replay hash、完整指标归因均为 Rust 扩展，Python 基线无对应行为。

## 7. 场景 JSON 与示例

`Scenario`：`{ "config": BacktestConfig, "contracts": [ContractSpec...], "strategy": StrategySpec, "events": [EventEnvelope...] }`（`strategy` 默认 `noop`，`events` 可由 `--events` JSONL 覆盖）。

- 配置/合约/事件全部沿用 `quant-core`/`quant-events` 的 serde 形状；Decimal 一律字符串；枚举 `SCREAMING_SNAKE_CASE`（`accounting` 为 snake_case）。
- `StrategySpec`（serde tag `kind`，snake_case）：`scripted_targets { targets: {"0":"1", ...} }`（调用序号 -> 带符号目标仓位）、`scripted_orders { orders: {"0":[{OrderRequest...}]} }`、`noop`。
- `OrderRequest` 字段：`symbol`、`side`、`order_type`（默认 `MARKET`）、`quantity`、`price`、`time_in_force`（默认 `GTC`）、`reduce_only`、`pair_id`、`client_order_id`；Builder：`market/limit/with_time_in_force/with_reduce_only/with_pair_id/with_client_order_id`。
- JSONL 事件加载：一行一个 `EventEnvelope`，解析错误报 1-based 行号（`InvalidScenario("invalid event JSON on line N: ...")`）。
- Rust API：`BacktestEngine::new(config, contracts, Box<dyn Strategy>)`、`with_default_strategy`、`process_event(EventEnvelope)`、`process_envelope(&EventEnvelope)`（零拷贝热路径）、`process_events`、`run(self, events)`、`finish(&mut self)`（重复调用报 `InvalidConfig`）；`Scenario::{from_json_str, from_json_file, with_events_jsonl_str, with_events_jsonl_file, run, to_json_pretty}`、`run_scenario/run_scenario_json/parse_events_jsonl/load_events_jsonl`。
- 示例 CLI：`--scenario <json> [--events <jsonl>] [--output <file>] [--expect-hash <hex>]`；stdout/`--output` 输出完整结果 JSON，stderr 输出摘要 JSON（`replay_hash/events/strategy_invocations/orders/fills/warnings/final_cash/final_equity/total_return_pct/max_drawdown_pct/num_trades`）。

## 8. 自研最小事件循环 vs NautilusTrader / HftBacktest（§8 书面结论）

评估基于文档/公开 API 与现有仓库约束（未做完整第三方原型集成 spike；本条为决策记录，若未来需求变化按触发条件重新评估，登记 `docs/p6/TODO.md`）。

| 维度 | 自研 `quant-backtest`（本轮选择） | NautilusTrader | HftBacktest |
| --- | --- | --- | --- |
| 与现有事件契约衔接 | 直接消费 `quant_events::EventEnvelope`（同一 P1–P5 事件流/序列校验/`InstrumentId`/`ContractSpec`），零转换 | 自有 `Data`/`OrderEvent`/`Event` 模型与 `Instrument` 定义，需要双向适配层；`Decimal`/精度与 `quant-core` 语义不同 | 自有事件/合约/状态模型，输入通常要求其专属回放数据格式（npz/parquet 结构），需要额外转换与字段映射 |
| 依赖与构建成本 | 运行时无新增第三方依赖（复用 workspace 已有 crate），编译增量为 0 个外部 crate | Rust + Python 混合的大体量依赖树，编译时间与二进制体积显著增加；版本/特性组合多 | 依赖较专注（Rust core + Python），但引入其数据格式/撮合配置与构建链，仍需适配我们的 Decimal 会计与报告结构 |
| 会计语义与 Python 基线对齐 | 逐字段对齐现有 `backtest/engine.py` 现金账本/费用/滑点/资金费率/风控/指标，可直接做跨语言回归 | 自有账户/保证金/费用模型，难以逐字段复现 Python 基线；需要大量 override 才能对齐 | 侧重 HFT 逐笔/L2 撮合与延迟模拟，不提供与本项目 Python 基线一致的资金费率结算/风控/指标语义 |
| 本阶段需求覆盖 | 确定性时钟、延迟、TTL、L2 walk、队列位置、部分成交、IOC/FOK/GTC、reduce-only、精度/最小名义、决策级风控、funding cap/history、Margin 准入/强平、跨所双腿延迟/offset/`pair_id`、replay hash、完整审计报告——全部已实现并有 43 Rust 测试 + 4 Python 对照测试 | 功能全面（撮合、组合、账户、回测引擎），但学习/配置成本高，很多能力超出当前离线研究阶段所需 | 撮合/盘口回放能力强（尤其 L2/纳秒级），但保证金/资金费率/跨所业务模型与我们的规格不匹配 |
| 扩展/维护可控性 | 4.4k 行源码（含测试/基准约 7.1k 行）可读可审计，`#![forbid(unsafe_code)]`，错误类型化，结构化日志 | 上游演进快，API 变更与调试成本高 | 上游演进与数据格式约束；定制内部行为需 fork 或上游贡献 |
| 风险 | 撮合模型简化（K 线触碰/单一 queue counter/无 hidden liquidity），仅覆盖当前研究需求 | 集成/对齐成本高，可能拖延 P7；基线不可比 | 数据格式/成本模型适配成本高；仍要自研资金费率/保证金/基线对照部分 |

**结论**：P6 阶段自研最小事件循环成本明显更低，且是唯一能直接复用 `EventEnvelope`/`ContractSpec`/`L2OrderBook` 并逐字段对齐 Python 基线、输出可复现 replay hash 与完整审计报告的方案。已交付的引擎覆盖 P6 全部门禁（可重复回放哈希一致、与 Python 差异可解释、PnL/风险指标完整、不宣称盈利能力）并在 4 项 Criterion 基准中达到 ≈0.2–1.1M events/s 量级（`docs/p6/BENCH.md`），满足 P7 中频策略回放需要。

**重新评估触发条件**（登记 `docs/p6/TODO.md`）：P7 若要求历史真实 L2 深度的纳秒级撮合、多策略/多资产组合簿记、或交易所级撮合规则（隐藏单/冰山/A-S 队列概率模型）且自研成本超过集成成本，再做 HftBacktest/NautilusTrader 的 spike 对比与迁移评估；在此之前不引入重型外部回测框架。

## 9. 测试与验证策略

- **单元/集成测试（Rust 43）**：
  - lib 单测 8：持仓开/加/减/翻转、UTC funding 边界、spot 往返现金、永续 funding 扣费、乱序拒绝、replay hash 稳定性、scenario 辅助 2 项。
  - `accounting_funding` 10：精确现金/费用/滑点账本、加权平均/减仓/翻转 PnL、合约乘数、资金费率历史/上限/边界对齐/空头收取/assumed rate/无边界不结算、Sharpe/回撤/年化、Cash 默认与 Margin 杠杆校验、非法请求审计报告。
  - `execution_microstructure` 15：精度取整与 min_notional、风控拒单原因、日亏损恢复、reduce-only、限价触碰/挂单/回测结束取消、TTL 过期、IOC/FOK、盘口多档部分成交/流动性不足取消、可跨越限价先 taker 后挂单成交、队列位置被 K 线成交量消耗、trade print 部分成交、延迟到后续市场状态、盘口 gap 失效直到新 snapshot、Margin 准入/费用/权益/强平与撤单、请求 builder。
  - `determinism_and_interop` 9：分块/重复回放哈希与 JSON 完全一致、输出变化哈希变化、前缀无 look-ahead、跨所双腿延迟/时钟偏移/`pair_id`、策略异常转 warning、Scenario JSON/JSONL 往返与损坏行号、每单终态审计与 fill 一致性、MissingContract/非法 K 线/坏 schema/乱序/finish 后再处理、Liquidation 事件更新 mark 且策略可见。
  - `fixture_golden` 1：`fixtures/p6` 场景的 golden 结果、手算经济性断言、JSONL 等价与分块拼接等价。
- **Python 对照 4**：见 §6.1。
- **门禁**：fmt/clippy/test/audit/bench/example/pytest/mypy/ruff 实测见 `docs/p6/BENCH.md` 与迁移计划 §9.6。

## 10. 已知限制

- 单线程、单策略、内存态；`run`/`finish` 一次性构造全部输出向量，大规模长回测占用随事件数线性增长。
- 事件号必须全局按 canonical 时间非递减；无乱序缓冲/水位线。
- 撮合为简化模型：K 线路径未知（触碰即按成交量与队列近似）、无隐藏/冰山单、无交易所级优先规则（仅单计数器 `queue_ahead`）、无止损/条件单、无期权/现货保证金规则、单一 `quote_asset` 现金账户。
- margin 模式为简化孤立式账本：资金费只调现金、无跨仓保证金池/分层维持保证金/强平价/ADL；占位维护参数不可当作真实风控数据。
- 资金费率历史仅来自收到的 `FundingEvent`，缺失时用常量 `assumed_funding_rate`；单步最多结算 100,000 个边界。
- 无 Parquet/`quant-storage` 历史数据读入、无 PyO3 绑定、无真实策略/特征接入 P7（见 `docs/p6/TODO.md`）。
