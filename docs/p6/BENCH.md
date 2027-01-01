# P6 事件驱动回测引擎基准与实测报告

> 本文件记录 P6「事件驱动回测」的**真实测量结果**（非估算、非占位），由 `rust/crates/quant-backtest/benches/backtest_bench.rs`、`examples/backtest.rs`、`examples/soak.rs`、`fixtures/p6/`、`rust/scripts/bench_gate.py`、`tests/test_rust_backtest_interop.py` 与 `tests/test_rust_backtest_pyo3.py` 在本机 macOS ARM64 上执行产出；第二轮 P6-TODO 收口后的数字已全部刷新。
> 设计与语义见 `docs/p6/DESIGN.md`，验收总表见 `docs/RUST_MIGRATION_PLAN.md` §9.6，待确认/后续事项见 `docs/p6/TODO.md`。

## 1. 环境

| 项 | 值 |
| --- | --- |
| 机器 | Apple M1 Pro，32 GB（`34359738368` bytes），ARM64 |
| 系统 | macOS 26.5.2（build `25F84`） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，host `aarch64-apple-darwin`；`cargo-audit 0.23.0`；Python 3.12（`uv run --no-sync`） |
| 构建 | Criterion `bench` profile（继承 release 优化）；Soak/release example 用 `--release --no-default-features`（避免本地直接执行动态链接 DuckDB 的 rpath 限制；`cargo run` 默认 feature 可正常运行） |
| 分支 | `feature/rust-quant-engine`（本地提交，未推送 `main`） |
| 测量日期 | 2027-01-01 |
| 负载 | 本机同一会话内执行，未做 CPU 绑核/空闲隔离；Criterion 默认 100 样本，`--warm-up-time 1 --measurement-time 2` |

## 2. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd /Users/wen/Code/crypto_quant_framework

# 6 项 Criterion 基准（约 15 秒）+ 预算门禁（超预算退出码 1）
cargo bench --manifest-path rust/Cargo.toml -p quant-backtest --bench backtest_bench -- \
  --warm-up-time 1 --measurement-time 2
python3 rust/scripts/bench_gate.py

# Golden 场景（内嵌事件 / JSONL / 分块 / storage 回放）
cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl \
  --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8
# P4 已提交 Parquet 样例（多 venue 历史样例，非 P6 5 事件场景）的 storage 回放演示：
cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- \
  --scenario fixtures/p6/scenario.json --storage-root fixtures/p4/parquet_sample \
  --venue binance --symbol BTC-USDT --expect-hash eccf971960793ffce22fa108ee75ece8

# 正确性与确定性（quant-backtest 76 项；含默认 feature 与 --no-default-features）
cargo test --manifest-path rust/Cargo.toml -p quant-backtest
cargo test --manifest-path rust/Cargo.toml -p quant-backtest --no-default-features

# 大规模 soak（release；不写文件）
cargo build --manifest-path rust/Cargo.toml --release -p quant-backtest --no-default-features --example soak
rust/target/release/examples/soak --events 500000 --symbols 1 --orders-every 250
rust/target/release/examples/soak --events 500000 --symbols 1 --orders-every 250 --no-curve
rust/target/release/examples/soak --events 1000000 --symbols 4 --orders-every 250 --no-curve

# Python 基线对照（4 项）+ PyO3（6 项）
uv run --no-sync pytest tests/test_rust_backtest_interop.py tests/test_rust_backtest_pyo3.py -q
```

`backtest_bench` 的固定场景（单 symbol `binance:BTC/USDT:SPOT`，价格精度 `0.01`、数量精度 `0.001`，`initial_cash=100000`，maker `0.0002`/taker `0.0005`，滑点 5 bps，关闭风控上限、资金费率）：

- **`backtest_engine/candle_noop_1000`**：1000 根 1m K 线（价格 100.00–139.00 循环，量 10，无策略），每轮新建 `with_default_strategy` 引擎 → 逐条 `process_envelope` → `finish()`，`Throughput::Elements(1000)`。
- **`backtest_engine/candle_noop_1000_no_curve`**：同上但 `record_equity_curve=false`（不构造逐事件 `EquityPoint`，`finish()` 仅 1 个终值点）。
- **`backtest_engine/candle_market_orders_1000`**：1000 根 K 线 + 每 50 根一笔市价单（共 20 笔，买卖交替，数量 1），覆盖下单/校验/风控/成交/记账/权益点。
- **`backtest_engine/limit_touched_1000`**：1000 根 K 线（区间 94–101，收 100，量 1000），每根挂 1 笔限价买 @95 数量 0.1；到达后当根 K 线区间触及即以 maker 成交（1000 笔挂单 + 1000 笔成交）。
- **`backtest_engine/book_delta_matching_1001`**：1 条 `OrderBookSnapshot`（bid 99.90×5 / ask 100.10×5，sequence 100）+ 1000 条 `OrderBookDelta`（`U=last+1,u=last+2,pu=last` 严格链接）+ 每 100 步一笔市价买 0.05（走盘口 ask 档位）。
- **`backtest_engine/candle_multi_symbol_4000`**：BTC/ETH/SOL/XRP 4 个 spot symbol 各 1000 根 1m K 线交错（4000 事件），每 250 事件一笔市价单 0.5（共 16 笔）。

## 3. `quant-backtest` Criterion 实测（6 项）

| 基准 | 含义 | 95% CI（Criterion time line） | 中位估计（estimates median） | 折合吞吐 | 单事件均摊 |
| --- | --- | --- | ---: | ---: | ---: |
| `backtest_engine/candle_noop_1000` | 1000 根 K 线 + noop 策略（记权益点） | 1.0898 – 1.1398 ms | **1.086 ms** | ≈921 Kelem/s | ≈1.09 µs |
| `backtest_engine/candle_noop_1000_no_curve` | 同上，`record_equity_curve=false` | 826.00 – 835.02 µs | **0.823 ms** | ≈1.22 Melem/s | ≈0.82 µs |
| `backtest_engine/candle_market_orders_1000` | 1000 根 K 线 + 20 笔市价单 | 1.5660 – 1.5752 ms | **1.564 ms** | ≈639 Kelem/s | ≈1.56 µs |
| `backtest_engine/limit_touched_1000` | 1000 根 K 线触碰并成交 1000 笔限价单 | 5.9163 – 6.1412 ms | **5.927 ms** | ≈169 Kelem/s | ≈5.93 µs |
| `backtest_engine/book_delta_matching_1001` | 1 snapshot + 1000 delta + 10 笔盘口市价单 | 1.9348 – 1.9589 ms | **1.929 ms** | ≈519 Kelem/s | ≈1.93 µs |
| `backtest_engine/candle_multi_symbol_4000` | 4 symbol × 1000 K 线 + 16 笔市价单 | 8.2498 – 8.3506 ms | **8.229 ms** | ≈486 Kelem/s | ≈2.06 µs |

要点：

- **事件循环开销 ≈0.82–1.09 µs/事件**：noop 场景每事件包含 `validate()`、合约查找、canonical 时间戳计算、`process_due` 有序定时器队列检查、`check_liquidation`、`Decimal` 权益计算与向量写入；关闭逐事件权益点（`no_curve`）后单事件成本下降约 24%（1.086 → 0.823 ms，符合省去每事件 5 个 `Decimal` 字段 `EquityPoint` 构造与 1000 点向量写入的预期）。≈0.92–1.22M events/s 足以覆盖 P7 中频策略（分钟级 K 线/逐笔）研究回放。
- **市价单 ≈+0.48 µs/事件均摊**：1000 根 K 线中 20 笔市价单（每笔含精度/名义校验、决策级风控、滑点价格、费用、持仓与订单报告更新），总耗时 1.564 ms vs noop 1.086 ms，单笔订单额外成本约 24 µs。
- **限价触碰 ≈5.93 µs/事件**：每根 K 线按 `working_by_symbol` 索引遍历该 symbol 挂单并逐笔完成 maker 成交与订单报告更新；本场景每根 K 线新挂 1 单并立即成交。与 P6 首轮（5.36 ms）相比约 +10%，主要来自按 symbol 挂单索引与定时器队列的插入/回插登记开销（换取 `resting_limit_ids`/`process_due` 从 O(working) 全量扫描变为按 symbol/有序队列，避免大量并发挂单/多 symbol 时退化）；连续两次测量间 Criterion 报告变化 −0.49%（噪声内），仍远低于 12 ms 预算。
- **盘口撮合 ≈1.93 µs/事件**：1001 事件中每条 delta 经 `quant-orderbook` 序列校验 + 簿更新 + `BookView` 刷新（最多 25 档），10 笔市价单逐档吃单并生成成交。
- **多 symbol ≈2.06 µs/事件**（4 symbol 交错、每 250 事件一单）：单 symbol 事件成本仍为微秒级，按 symbol 隔离市场状态与挂单索引后无跨 symbol 串扰。
- **预算门禁**（`rust/scripts/bench_gate.py` 读取 `new/estimates.json` 的 median，对比 `bench_budget.json`，预算约为基线 2–3×，用于拦截大回归而非噪声）：

| 基准 | 实测 median ms | 预算 ms | 结果 |
| --- | ---: | ---: | --- |
| `backtest_engine/candle_noop_1000` | 1.086 | 3.50 | OK |
| `backtest_engine/candle_noop_1000_no_curve` | 0.823 | 2.50 | OK |
| `backtest_engine/candle_market_orders_1000` | 1.564 | 4.50 | OK |
| `backtest_engine/limit_touched_1000` | 5.927 | 12.00 | OK |
| `backtest_engine/book_delta_matching_1001` | 1.929 | 5.50 | OK |
| `backtest_engine/candle_multi_symbol_4000` | 8.229 | 15.00 | OK |

- **样本/离群**：Criterion 默认 100 样本；本报告为单次运行（未做多轮均值对比），同一机器重跑预计 ±5–10% 波动；数值用于量级判断，不作 SLA。

## 4. Golden 场景、CLI 与 storage 回放实测

```text
$ cargo run --release --manifest-path rust/Cargo.toml -p quant-backtest --example backtest -- \
    --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl \
    --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8
# exit 0；stderr 摘要：
{"events":5,"fills":3,"final_cash":"9803.859775000","final_equity":"10007.859775000","max_drawdown_pct":"0.0599169564464966756537191500","num_trades":0,"orders":3,"replay_hash":"c6370382d9acc7d3d5ec07cffec6d9b8","strategy_invocations":5,"total_return_pct":"0.0795987961869588600559977100","warnings":0}
# /tmp/p6_result.json 与 fixtures/p6/golden_result.json 解析后完全相等
```

- 场景经济性：市价买 1 @100.05（taker 费 0.050025）；09:00 K 线跨 08:00 UTC 资金费率边界，按 02:00 观测费率 0.0002 与 mark 105 支付 0.021；96 限价挂单被 09:00 K 线区间（低 94、量 5000）以 maker 96 成交（费 0.0192）；11:00 收 102 时多头 2 张（加权成本 98.025），110 限价卖未成交 → `backtest_end` 撤销。`final_cash=9803.859775`、`final_equity=10007.859775`、`total_fees=0.069225`、`total_funding_pnl=-0.021`。
- 内嵌事件（不传 `--events`）、`events.jsonl`、`events_chunk_a.jsonl + events_chunk_b.jsonl` 拼接、`quant-storage` raw 层反序写入（同一批 golden 事件）后加载重排四条路径都产生**完全相同的 hash 与结果**（`fixture_golden`/`storage_replay`/`cli_exit_code` 测试与 `--expect-hash` 多重锁定，hash `c6370382d9acc7d3d5ec07cffec6d9b8`）。另用仓库已提交的 `fixtures/p4/parquet_sample`（P4 多 venue 历史样例，不是 P6 的 5 事件集合）验证真实 Parquet 布局加载：按 `--venue binance --symbol BTC-USDT` 过滤后 replay 11 事件、3 订单、2 成交、1 条 `sequence gap ... order book invalidated` warning，`final_cash=10114.188`、`final_equity=-31985.812`、`replay_hash=eccf971960793ffce22fa108ee75ece8`（该场景价格远高于 P6 初始现金 10000，负权益是成交/持仓会计结果，仅用于验证 storage 读入路径；`storage_loader_reads_committed_p4_parquet_sample` 断言 13 事件、canonical 时间单调、venue 过滤非空且少于 13 事件）。
- `--expect-hash` 不匹配（`cli_exit_code`：stderr 含 `replay hash mismatch: expected 0000..., got c637...`）、非法 JSON/未知 schema、乱序事件、缺失合约、缺失 scenario 文件、未知参数均以非零退出码失败并输出 `backtest error: ...`；成功时 `--output` 写出结果文件且 stdout 为空、stderr 为摘要 JSON；未传 `--output` 时 stdout 为完整 JSON。
- 二进制与 example 共用 `cli::execute`；二进制用 `env!("CARGO_BIN_EXE_quant-backtest")` 在 `cli_exit_code`/`storage_replay` 测试中真实拉起进程断言退出码与输出。

## 5. 大规模 Soak 实测（`examples/soak.rs`，release）

合成流：每个事件一根 1m K 线（价格 100.00–139.99 循环，量 10），多 symbol 交错（时间步 4ms/事件），每 250 个策略调用一笔市价单 0.5（买卖交替），初始现金 1,000,000，maker 0.0002 / taker 0.0005 / 滑点 1 bps。

| 参数 | 耗时 | 吞吐 | 订单 / 成交 | 权益点数 | 终值权益 | replay_hash |
| --- | ---: | ---: | --- | ---: | --- | --- |
| 500,000 事件 × 1 symbol，curve on | 799.6–811.2 ms | 616–625k ev/s | 2000 / 2000 | 500,000 | `1001178.750062500000` | `d72e83530b9504bb03c612f1a583417a` |
| 500,000 事件 × 1 symbol，`--no-curve` | 537.1 ms | 931k ev/s | 2000 / 2000 | 1 | `1001178.750062500000` | `228baa96f1401fd0bcf8fe9f79494ee3` |
| 1,000,000 事件 × 4 symbol，`--no-curve` | 1626.5–1640.1 ms | 610–615k ev/s | 4000 / 3939 | 1 | `999868.6091835000000` | `341edf8c465a821637d95958628d513d` |
| 200,000 事件 × 4 symbol，curve on | 483.5 ms | 414k ev/s | 800 / 789 | 200,000 | `999985.7566337000000` | `ff7a8b20b4572a45cb99b9afedc5c4d0` |

- 确定性：相同参数重复运行（500k no-curve 两次）得到相同 `replay_hash=228baa96f1401fd0bcf8fe9f79494ee3` 与相同终值权益；`--no-curve` 与 curve on 终值权益/订单/成交完全一致，仅因权益点不同导致 hash 不同（预期行为）。
- 资源：`/usr/bin/time -l` 记录 500k curve on 峰值 RSS ≈343 MB（`342,966,272` bytes），1M × 4-symbol no-curve 峰值 RSS ≈511 MB（`510,590,976` bytes）。**注意**：soak 示例在计时前预生成全部 `EventEnvelope` 向量（1M 事件约占数百 MB），RSS 包含输入事件本身；引擎输出侧 `equity_curve` 随事件数线性增长（500k 点），`fills`/`orders` 随订单数增长。
- 结论：单线程内存态在 100 万事件量级耗时 1.6 秒左右（≈0.6M events/s），未见随事件数超线性退化；更长/更大规模（内存上限、流式输出/分块入参）仍登记 `docs/p6/TODO.md`。

## 6. Python 基线与 PyO3 实测

`uv run --no-sync pytest tests/test_rust_backtest_interop.py -q` → **4 passed**（约 0.2 s，含首次 `cargo build --no-default-features --example backtest` 增量检查）。

| 场景 | Rust vs Python 结果 |
| --- | --- |
| Spot 执行（10 bar，10 笔订单：5 成交/4 拒单/1 挂单取消） | cash `100061.26829575`、equity `100008.76829575`、权益曲线 10 点（时间戳+权益）逐点相等；5 笔 fill（价/费/realized/方向/maker）与最终 short -0.5 @105.01 仓位完全相等；`num_trades=2`、`win_rate_pct=50`、`profit_factor=9.508353221957040572792362768` 相等；`total_return_pct`/`max_drawdown_pct` 末位差异 ≈2.7e-25/2.1e-25 相对（Decimal 除法舍入，容差 1e-20）；`sharpe_ratio` 25.515463749003555 vs 25.515463749023407（相对 7.8e-13，容差 1e-9）；`--events` JSONL + `--expect-hash` 复跑结果逐字段相等 |
| 永续资金费率（5 bar，multiplier 10，8h 边界） | 3 笔 trade + 2 笔 funding：funding `-0.21`（2 张 @105, ts=08:00）与 `+0.11`（1 张 @110, ts=16:00）完全一致；`total_funding_pnl=-0.1`；cash `100046.469165`、equity 同值、5 点权益曲线、最终 FLAT 仓位（realized 48.65）与 Python 精确相等；`num_trades=2`、`win_rate_pct=50`；比率指标末位差异 ≤ 7e-26 相对；Sharpe 相对差异 8.8e-14 |
| 日亏损轨（3 bar，`daily_loss_limit=5`，浮亏 -10） | 订单 `FILLED`/`REJECTED(daily_loss_limit)`；Python rejected fill 含「当日盈亏」；cash `9900`、equity `9990`、3 点权益曲线精确相等；`num_trades=0`、`win_rate_pct=None` |
| 熔断开关（1 bar，`trading_halted=true`） | Rust `REJECTED(trading_halted)`、0 fill；Python 1 笔 rejected fill 含「kill switch」；cash `10000` 与 1 点权益曲线相等 |

`uv run --no-sync pytest tests/test_rust_backtest_pyo3.py -q` → **6 passed**：

- `run_backtest_scenario_json`（内嵌事件）结果与 `fixtures/p6/golden_result.json` 解析后相等，`backtest_replay_hash` 返回 `c6370382d9acc7d3d5ec07cffec6d9b8`；
- 省略 `events_jsonl` 时使用场景内嵌事件；传入 JSONL 覆盖内嵌事件；
- Decimal 输出为精确字符串（`final_cash="9803.859775000"`、`final_equity="10007.859775000"`、`fills[0].price="100.05"`）；
- 错误映射：坏 scenario JSON → `ValueError`；坏 JSONL（line 1）→ `ValueError` 含 `line 1`；`initial_cash` 非数字 → `ValueError`；
- 哈希跨调用稳定；`ruff check` 通过、`mypy --strict` 无错误。

差异解释（与 `docs/p6/DESIGN.md` §6.2 一致）：① 未触及限价 Python 拒绝、Rust 默认挂单至触发或 `backtest_end` 取消；② Python 把拒单放进 `fills`，Rust 用独立 `OrderReport` 审计；③ 比率指标 28 位 Decimal 除法末位舍入差（≤1e-25 相对，已决策保留并在容差/文档声明），Sharpe f64 运算顺序差（≤1e-12 相对）；④ 盘口/队列/延迟/条件单/撤单/保证金/PyO3/replay hash 是 Rust 扩展。

## 7. 全量质量门禁实测

| 门禁 | 实测结果 |
| --- | --- |
| `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过（修改后先 `cargo fmt --all` 再复检） |
| `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过，0 错误 0 警告（修复：`storage.rs` redundant closure、bench `useless_vec`、`matching_orders` needless lifetime、新文件格式等） |
| `cargo test --manifest-path rust/Cargo.toml --workspace` | **414 passed, 0 failed, 0 ignored**（P5 基线 338 + `quant-backtest` 76：lib 11 + `accounting_funding` 10 + `candle_vs_tape` 2 + `cli_exit_code` 4 + `determinism_and_interop` 9 + `execution_microstructure` 15 + `feature_strategy` 3 + `fixture_golden` 1 + `margin_rules` 2 + `matching_orders` 9 + `runtime_options` 3 + `storage_replay` 5 + doctest 2） |
| `cargo test --manifest-path rust/Cargo.toml -p quant-backtest --no-default-features` | **66 passed, 0 failed, 0 ignored**（关闭 `storage`/`features` feature：跳过 storage/feature 测试，其余 64 项 + 2 doctest（storage 示例条件跳过）通过） |
| `cargo audit --file rust/Cargo.lock` | 417 crate dependencies（未新增外部 crate；新增依赖边均为 workspace 本地包 `quant-backtest → quant-storage/quant-features` 与 `quant-py → quant-backtest`），**0 漏洞**，1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，退出码 0） |
| `cargo bench -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2` + `python3 rust/scripts/bench_gate.py` | 6 项实跑，全 OK（见 §3；阈值 2–3× 基线，超限退出码 1） |
| `cargo run --release -p quant-backtest --example backtest -- --scenario fixtures/p6/scenario.json --events fixtures/p6/events.jsonl --output /tmp/p6_result.json --expect-hash c6370382d9acc7d3d5ec07cffec6d9b8` | 退出码 0，hash 匹配，结果与 `fixtures/p6/golden_result.json` 解析后相等（见 §4） |
| Soak（§5 四条命令） | 通过，数字与确定性见 §5 |
| `uv run --no-sync pytest tests/test_rust_backtest_interop.py tests/test_rust_backtest_pyo3.py -q` | **10 passed**（4 基线对照 + 6 PyO3） |
| `uv run --no-sync pytest tests/ -q -m "not live" --basetemp=/tmp/p6_pytest_tmp` | **653 passed, 8 deselected, 1 warning**（P5 基线 643 + 4 项 baseline 对照 + 6 项 PyO3） |
| `TMPDIR=/tmp uv run --no-sync mypy .` | **883 errors in 94 files**（与 P0–P5 基线持平；checked 226 source files，较 P5 多 2 个新测试文件） |
| `uv run --no-sync ruff check tests/test_rust_backtest_interop.py tests/test_rust_backtest_pyo3.py rust/scripts/bench_gate.py` | All checks passed（修复 `bench_gate.py` `TRY004`：非对象 JSON 抛 `TypeError`） |
| `TMPDIR=/tmp uv run --no-sync mypy --strict stubs/crypto_quant_core.pyi scripts/generate_p1_golden_fixtures.py tests/test_rust_core_parity.py tests/test_rust_backtest_interop.py tests/test_rust_backtest_pyo3.py` | Success: no issues found in 5 source files（CI 的 strict 步骤已纳入两个 P6 测试文件） |
| `cargo test -p quant-backtest --doc`（默认与 `--no-default-features`） | 2 passed（golden 实跑断言 hash；storage `no_run` 示例条件编译） |
| MSRV 1.88 | `cargo +1.88.0 test -p quant-backtest` → **76 passed**（默认 feature，含 storage/features 与 doctest）；`cargo +1.88.0 test -p quant-backtest --no-default-features` → **66 passed**；`rustc 1.88.0 (6b00bc388 2025-06-23)`。workspace 全量 `cargo +1.88.0 check --workspace --all-targets` 失败：`iceoryx2-pal-posix@0.11.0`/`iceoryx2-pal-print@0.11.0` 要求 rustc 1.89（P3 依赖，与 workspace 声明 `rust-version = "1.88"` 不一致，属既有问题，登记 TODO/P4 遗留） |

## 8. 口径与限制

- 基准为单机单次运行、未隔离 CPU/后台负载，跨机器/跨 Rust 版本数值会不同；bench 门禁阈值按本机基线约 2–3× 设置，用于拦截数量级回归。
- 基准未覆盖大量并发挂单（数千笔/每 symbol）、超长单 symbol 百万事件（soak 已有 500k/1M 数据但不含挂单风暴）与真实 L2 深度数据。
- 单事件均摊成本默认包含每事件一条 `EquityPoint`；如只需成交与最终权益可用 `record_equity_curve=false`（≈−24% 事件循环成本，`num_bars=1` 且 `total_return_pct=0`/`sharpe_ratio=None`）。
- benchmark 中所有价格/数量均为精确 Decimal；费用/滑点/资金费率计算全部走 checked `Decimal` 运算，无浮点（Sharpe 除外，按 Python 基线使用 f64 计算后转回 Decimal）。
- Criterion 结果目录 `rust/target/criterion/` 为构建产物，不入库。
