# P6 事件驱动回测引擎基准与实测报告

> 本文件记录 P6「事件驱动回测」的**真实测量结果**（非估算、非占位），由 `rust/crates/quant-backtest/benches/backtest_bench.rs`、`examples/backtest.rs`、`fixtures/p6/` 与 `tests/test_rust_backtest_interop.py` 在本机 macOS ARM64 上执行产出。
> 设计与语义见 `docs/p6/DESIGN.md`，验收总表见 `docs/RUST_MIGRATION_PLAN.md` §9.6，待确认/后续事项见 `docs/p6/TODO.md`。

## 1. 环境

| 项 | 值 |
| --- | --- |
| 机器 | Apple M1 Pro，32 GB（`34359738368` bytes），ARM64 |
| 系统 | macOS 26.5.2（build `25F84`） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，host `aarch64-apple-darwin` |
| 构建 | Criterion `bench` profile（继承 release 优化）；example 用 `--release` 与 debug 验证 |
| 分支 | `feature/rust-quant-engine`（本地提交，未推送） |
| 测量日期 | 2027-01-01 |
| 负载 | 本机同一会话内执行，未做 CPU 绑核/空闲隔离；Criterion 默认 100 样本，`--warm-up-time 1 --measurement-time 2` |

## 2. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd /Users/wen/Code/crypto_quant_framework

# 4 项 Criterion 基准（约 9 秒）
cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench -- \
  --warm-up-time 1 --measurement-time 2

# Golden 场景（内嵌事件 / JSONL / 分块）
cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl \
  --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8

# 正确性与确定性（Rust 43 项）
cargo test --manifest-path rust/Cargo.toml -p quant-backtest

# Python 基线对照（4 项；自动增量构建 debug example）
uv run --no-sync pytest tests/test_rust_backtest_interop.py -q
```

`backtest_bench` 的固定场景（全部单 symbol `binance:BTC/USDT:SPOT`，价格精度 `0.01`、数量精度 `0.001`，`initial_cash=100000`，maker `0.0002`/taker `0.0005`，滑点 5 bps，关闭风控上限、资金费率）：

- **`backtest_engine/candle_noop_1000`**：1000 根 1m K 线（价格 100.00–139.00 循环，量 10，无策略），每轮新建 `with_default_strategy` 引擎 → 逐条 `process_envelope` → `finish()`，`Throughput::Elements(1000)`。
- **`backtest_engine/candle_market_orders_1000`**：同上 1000 根 K 线 + 每 50 根一根一根市价单（共 20 笔，买卖交替，数量 1），覆盖下单/校验/风控/成交/记账/权益点。
- **`backtest_engine/limit_touched_1000`**：1000 根 K 线（区间 94–101，收 100，量 1000），每根挂 1 笔限价买 @95 数量 0.1；到达后当根 K 线区间触及即以 maker 成交（1000 笔挂单 + 1000 笔成交）。
- **`backtest_engine/book_delta_matching_1001`**：1 条 `OrderBookSnapshot`（bid 99.90×5 / ask 100.10×5，sequence 100）+ 1000 条 `OrderBookDelta`（`U=last+1,u=last+2,pu=last` 严格链接，bid qty 2–4 / ask qty 1–5 循环）+ 每 100 步一笔市价买 0.05（走盘口 ask 档位）。

## 3. `quant-backtest` Criterion 实测

| 基准 | 含义 | 实测区间（95% CI） | 中位估计 | 折合吞吐 | 单事件均摊 |
| --- | --- | ---: | --- | ---: | ---: |
| `backtest_engine/candle_noop_1000` | 1000 根 K 线 + 默认 noop 策略的引擎主循环 | 1.0948 – 1.1039 ms | **1.0991 ms** | **905.91 – 913.41 Kelem/s**（≈910k） | ≈1.10 µs |
| `backtest_engine/candle_market_orders_1000` | 1000 根 K 线 + 20 笔市价单 | 1.5572 – 1.5760 ms | **1.5664 ms** | **634.53 – 642.16 Kelem/s**（≈638k） | ≈1.57 µs |
| `backtest_engine/limit_touched_1000` | 1000 根 K 线触碰并成交 1000 笔限价单（队列 0） | 5.3373 – 5.3882 ms | **5.3625 ms** | **185.59 – 187.36 Kelem/s**（≈186k） | ≈5.36 µs |
| `backtest_engine/book_delta_matching_1001` | 1 snapshot + 1000 delta + 10 笔盘口市价单 | 1.8988 – 1.9204 ms | **1.9094 ms** | **521.25 – 527.18 Kelem/s**（≈524k） | ≈1.91 µs |

要点：

- **事件循环开销 ≈1.1 µs/事件**：noop 场景每事件包含 `validate()`、合约查找、canonical 时间戳计算、盘口状态维护、空策略调用、`process_due` 定时器扫描、`check_liquidation`、权益点构造以及 `Decimal` 权益计算与 `EquityPoint`/`Fill` 向量写入；≈910k events/s 足以覆盖 P7 中频策略（分钟级 K 线/逐笔）研究回放。
- **市价单 ≈+0.47 µs/事件均摊**：1000 根 K 线中 20 笔市价单（每笔含精度/名义校验、决策级风控、滑点价格、费用、持仓与订单报告更新），总耗时 1.566 ms vs noop 1.099 ms，单笔订单额外成本约 23 µs（含 5 次 `Decimal` 乘除/费用与订单报告分配）。
- **限价触碰 ≈5.36 µs/事件**：每根 K 线遍历全部挂单（`resting_limit_ids` O(working) 过滤）并逐笔完成 maker 成交与订单报告更新；本场景每根 K 线新挂 1 单并立即成交，因此同时存在 1 笔工作单的扫描与 1 笔成交的记账；这是当前模型中相对最重的路径（每事件仍为微秒级）。若未来单 symbol 同时挂单达数千笔，需改为按价格/符号索引（见 `docs/p6/TODO.md`）。
- **盘口撮合 ≈1.91 µs/事件**：1001 事件中每条 delta 经 `quant-orderbook` 序列校验 + 簿更新 + `BookView` 刷新（最多 25 档），10 笔市价单逐档吃单并生成成交；相对 noop 多 ≈0.81 µs/事件（含 10 笔订单与盘口维护），说明 L2 路径处于可接受量级。
- **样本/离群**：Criterion 默认 100 样本；本报告为单次运行（未做多轮均值对比），同一机器重跑预计 ±5% 左右波动；数值用于量级判断，不作 SLA。

## 4. Golden 场景与示例 CLI 实测

```text
$ cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- \
    --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl \
    --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8
# exit 0；stderr 摘要：
{"events":5,"fills":3,"final_cash":"9803.859775000","final_equity":"10007.859775000","max_drawdown_pct":"0.0599169564464966756537191500","num_trades":0,"orders":3,"replay_hash":"c6370382d9acc7d3d5ec07cffec6d9b8","strategy_invocations":5,"total_return_pct":"0.0795987961869588600559977100","warnings":0}
# /tmp/p6_result.json 与 fixtures/p6/golden_result.json 解析后完全相等
```

- 场景经济性：市价买 1 @100.05（taker 费 0.050025）；09:00 K 线跨 08:00 UTC 资金费率边界，按 02:00 观测费率 0.0002 与 mark 105 支付 0.021；96 限价挂单被 09:00 K 线区间（低 94、量 5000）以 maker 96 成交（费 0.0192）；11:00 收 102 时多头 2 张（加权成本 98.025），110 限价卖未成交 → `backtest_end` 撤销。`final_cash=9803.859775`、`final_equity=10007.859775`、`total_fees=0.069225`、`total_funding_pnl=-0.021`。
- 内嵌事件（不传 `--events`）、`events.jsonl`、`events_chunk_a.jsonl + events_chunk_b.jsonl` 拼接三种回放路径产生**完全相同的 hash 与结果**（`fixture_golden` 测试与 `--expect-hash` 双重锁定）。
- `--expect-hash` 不匹配、非法 JSON/未知 schema、乱序事件、缺失合约均以非零退出码失败并输出 `backtest error: ...`。

## 5. Python 基线对照实测（`tests/test_rust_backtest_interop.py`）

`uv run --no-sync pytest tests/test_rust_backtest_interop.py -q` → **4 passed**（约 0.2 s，含首次 `cargo build` 增量检查；若 debug example 不存在则自动构建）。

| 场景 | Rust vs Python 结果 |
| --- | --- |
| Spot 执行（10 bar，10 笔订单：5 成交/4 拒单/1 挂单取消） | cash `100061.26829575`、equity `100008.76829575`、权益曲线 10 点（时间戳+权益）逐点相等；5 笔 fill（价/费/realized/方向/maker）与最终 short -0.5 @105.01 仓位完全相等；`num_trades=2`、`win_rate_pct=50`、`profit_factor=9.508353221957040572792362768` 相等；`total_return_pct`/`max_drawdown_pct` 末位差异 ≈2.7e-25/2.1e-25 相对（Decimal 除法舍入，容差 1e-20）；`sharpe_ratio` 25.515463749003555 vs 25.515463749023407（相对 7.8e-13，容差 1e-9）；`--events` JSONL + `--expect-hash` 复跑结果逐字段相等 |
| 永续资金费率（5 bar，multiplier 10，8h 边界） | 3 笔 trade + 2 笔 funding：funding `-0.21`（2 张 @105, ts=08:00）与 `+0.11`（1 张 @110, ts=16:00）完全一致；`total_funding_pnl=-0.1`；cash `100046.469165`、equity 同值、5 点权益曲线、最终 FLAT 仓位（realized 48.65）与 Python 精确相等；`num_trades=2`、`win_rate_pct=50`；比率指标末位差异 ≤ 7e-26 相对；Sharpe 相对差异 8.8e-14 |
| 日亏损轨（3 bar，`daily_loss_limit=5`，浮亏 -10） | 订单 `FILLED`/`REJECTED(daily_loss_limit)`；Python rejected fill 含「当日盈亏」；cash `9900`、equity `9990`、3 点权益曲线精确相等；`num_trades=0`、`win_rate_pct=None` |
| 熔断开关（1 bar，`trading_halted=true`） | Rust `REJECTED(trading_halted)`、0 fill；Python 1 笔 rejected fill 含「kill switch」；cash `10000` 与 1 点权益曲线相等 |

差异解释（与 `docs/p6/DESIGN.md` §6.2 一致）：① 未触及限价 Python 拒绝、Rust 默认挂单至触发或 `backtest_end` 取消（场景 A 的 @93 限价单，Python rejected fill 共 5 笔 vs Rust 4 拒单 + 1 取消）；② Python 把拒单放进 `fills`，Rust 用独立 `OrderReport` 审计；③ 比率指标 28 位 Decimal 除法末 1–4 位舍入差（≤1e-25 相对），Sharpe f64 运算顺序差（≤1e-12 相对）；④ 盘口/队列/延迟/保证金/replay hash 是 Rust 扩展。

## 6. 全量质量门禁实测

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过（首次对新增文件执行 `cargo fmt --all` 后复检通过） |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告（修复：`metrics.rs` 的 `Ok(...?)`、`strategy.rs` 手写 `Default`、`engine.rs` `type BookLevels` 别名与测试 helper `#[allow(too_many_arguments)]`、bench 改用 `std::hint::black_box`、测试 type alias 与模块级 allow） |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | **381 passed, 0 failed, 0 ignored**（P5 基线 338 + `quant-backtest` 43：lib 8 + `accounting_funding` 10 + `execution_microstructure` 15 + `determinism_and_interop` 9 + `fixture_golden` 1；doc-tests 1 不变） |
| `cargo audit --file rust/Cargo.lock` | 417 crate dependencies（P5 为 416），**0 漏洞**，1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，退出码 0）；新增依赖未引入新告警 |
| `cargo bench -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2` | 4 项实跑，见 §3（≈910k / 638k / 186k / 524k events/s） |
| `cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8` | 退出码 0，hash 匹配，结果与 `fixtures/p6/golden_result.json` 解析后相等（见 §4） |
| `uv run --no-sync pytest tests/test_rust_backtest_interop.py -q` | **4 passed**（ruff check 通过；`mypy --strict` 该文件无错误） |
| `uv run --no-sync pytest tests/ -q -m "not live" --basetemp=/tmp/p6_pytest_tmp` | **647 passed, 8 deselected, 1 warning**（P5 基线 643 + 4 项新对照测试） |
| `TMPDIR=/tmp uv run --no-sync mypy .` | **883 errors in 94 files**（与 P0–P5 基线持平；checked 224 source files，较 P5 多 1 个新测试文件） |
| `uv run --no-sync ruff check tests/test_rust_backtest_interop.py` | All checks passed（修正 11 处：import 排序与 `Decimal` 字面量 verbose 构造） |

## 7. 口径与限制

- 基准为单机单次运行、未隔离 CPU/后台负载，跨机器/跨 Rust 版本数值会不同；bench 未覆盖多 symbol、长事件流（>1e6 事件）内存增长、盘口多档大深度与大量并发挂单。
- 单事件均摊成本包含每事件一条 `EquityPoint`（`ts_ns/equity/cash/unrealized_pnl/margin_used` 五个 Decimal 字段）；如只需成交与最终权益，可后续增加关闭逐事件权益记录的配置（P6-TODO）。
- benchmark 中所有价格/数量均为精确 Decimal；费用/滑点/资金费率计算全部走 checked `Decimal` 运算，无浮点（Sharpe 除外，按 Python 基线使用 f64 计算后转回 Decimal）。
- Criterion 结果目录 `rust/target/criterion/` 为构建产物，不入库。
