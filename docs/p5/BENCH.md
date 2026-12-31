# P5 订单流特征引擎基准实测报告

> 本文件记录 P5「订单流特征引擎」的**真实测量结果**（非估算、非占位），由 `rust/crates/quant-features/benches/feature_bench.rs` 与 `examples/features.rs` 在本机 macOS ARM64 上执行产出。
> 设计与语义见 `docs/p5/DESIGN.md`，验收总表见 `docs/RUST_MIGRATION_PLAN.md` §9.5，待确认/后续事项见 `docs/p5/TODO.md`。

## 1. 环境

| 项 | 值 |
| --- | --- |
| 机器 | Apple M1 Pro，32 GB（`34359738368` bytes），ARM64 |
| 系统 | macOS 26.5.2（build `25F84`） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，host `aarch64-apple-darwin` |
| 构建 | `--release`（Criterion `bench` profile 继承 release 优化） |
| 分支 | `feature/rust-quant-engine`（本地提交，未推送） |
| 测量日期 | 2026-12-31 |
| 负载 | 本机同一会话内执行，未做 CPU 绑核/空闲隔离；Criterion 默认配置（未设 `sample_size`，即 100 样本），`--warm-up-time 1 --measurement-time 2` |

## 2. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd rust

# 4 项 Criterion 基准（约 11 秒）
cargo bench -p quant-features --bench feature_bench -- --warm-up-time 1 --measurement-time 2

# CLI 示例：13 事件 JSONL -> 4 个 bar（2 symbols，1s 周期）
cargo run --release -p quant-features --example features -- \
  --input ../fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5

# 正确性（在线==离线、无 look-ahead、边界与语义）
cargo test -p quant-features
uv run --no-sync pytest tests/test_rust_features.py -q
```

`feature_bench` 的固定参数：单 symbol `binance:BTC/USDT:LINEAR_PERPETUAL`、`interval=1s`、`depth_levels=5`、`funding_window=30`、`cross_venue_window=20`（无 pair）、每轮 1000 个事件、`Throughput::Elements(1000)`。两组输入：

- **trade 流**：1000 条 `TradeTick`，时间戳间隔 1ms（1 秒内），价格 `50000.{0..9}` 循环、数量 `0.5`、买卖方向交替（每次成交都触发对数收益/平方和与 OLS 充分统计量的 Decimal 运算）。
- **book 流**：1 条 `OrderBookSnapshot`（bid 3 档 / ask 3 档，sequence 100）+ 999 条 `OrderBookDelta`（时间戳间隔 1ms，买卖各 1 档，`U=u=pu+1` 严格链接，价格 `50000.{0..4}`、数量 1–4）；每条 delta 触发多档 OFI、深度/失衡/microprice 重算与 `top_bids/top_asks` 读取。

`feature_engine/*` 用 `iter_batched` 每轮新建引擎后处理全部事件 + `finish()`；`compute_batch/*` 直接调用 `compute_batch(&events, config)`（内部同样是新建引擎 → 逐条 `on_envelope` → `finish`）。

## 3. `quant-features` Criterion 实测

| 基准 | 含义 | 实测区间（95% CI） | 中位估计 | 折合吞吐 | 单事件均摊 |
| --- | --- | --- | ---: | --- | ---: |
| `feature_engine/trade_tick_1000` | 在线引擎逐条处理 1000 条 trade（1s bar，含收 bar JSON 无关的纯值计算） | 9.5147 – 9.5476 ms | **9.5300 ms** | **104.74 – 105.10 Kelem/s**（≈105.0k） | ≈9.53 µs |
| `feature_engine/book_delta_1000` | 在线引擎处理 1 snapshot + 999 delta（多档 OFI/深度特征） | 855.09 – 859.55 µs | **857.18 µs** | **1.1634 – 1.1695 Melem/s**（≈1.167M） | ≈0.857 µs |
| `compute_batch/trade_tick_1000` | `compute_batch` 批处理 1000 条 trade | 9.4942 – 9.5366 ms | **9.5130 ms** | **104.86 – 105.33 Kelem/s**（≈105.1k） | ≈9.51 µs |
| `compute_batch/book_delta_1000` | `compute_batch` 批处理 1 snapshot + 999 delta | 853.28 – 855.12 µs | **854.20 µs** | **1.1694 – 1.1720 Melem/s**（≈1.171M） | ≈0.854 µs |

要点：

- **在线与批量成本一致**：`feature_engine` 与 `compute_batch` 两组数字在各自区间内重叠（trade ≈9.51–9.53 ms，book ≈854–857 µs），与「批处理就是同一引擎顺序驱动」的实现一致，没有隐藏的第二套快路径。
- **book 路径 ≈0.86 µs/事件、≈1.17M events/s**：1 次 snapshot + 999 次 delta（每次多档 OFI + 全档深度/microprice/失衡/撤单回撤重算）仍处在亚微秒级，远快于交易所 L2 增量到达速率（Binance `depth@100ms` 单 symbol 约 10 事件/秒量级）。
- **trade 路径 ≈9.5 µs/事件、≈105k events/s**，比 book 路径慢约 11 倍：每笔成交需要 `Decimal::ln`（`rust_decimal::MathematicalOps`，高精度对数实现）以及大量 Decimal 乘除（slope 充分统计量、成交量、CVD）；这是精确十进制语义的成本，而非 I/O 或分配。若未来需要更高成交吞吐，可在 `realized_vol` 维度评估更廉价的精确对数近似（见 `docs/p5/TODO.md`），当前 100k trades/s 对研究/中频订单流（P7 场景）足够。
- **样本/离群**：Criterion 默认 100 样本；trade 组检出 7 个离群（online：3 high mild / 4 high severe；batch：1 high mild / 6 high severe）、book online 组 10 个（2 mild / 8 severe）、book batch 组 0 个。离群来自本机未隔离环境的调度抖动，置信区间已体现；结果用于量级判断，不作精确 SLA。
- **单次测量**：本报告为单次运行结果（未做多轮均值对比）；同一机器重跑预计有 ±5% 左右波动。

## 4. CLI 示例实测

```text
$ cargo run --release -p quant-features --example features -- \
    --input ../fixtures/p5/sample_events.jsonl --interval 1s --depth-levels 5
{"symbol":{"venue":"binance","base":"BTC","quote":"USDT","market_type":"LINEAR_PERPETUAL","native_symbol":"BTCUSDT"},"interval":"1s","window_open_ns":1700000000000000000,"window_close_ns":1700000001000000000,"values":{"ofi":"2.25","multi_level_ofi":"5.75","obi":"0","depth_imbalance":"0","microprice":"0","spread":"0","cvd":"0.0123","cvd_delta":"0.0123","trade_imbalance":"1","realized_vol":"0","slope":"0","liquidity_withdrawal":"0.1944444444444444444444444444","cross_venue_lead_lag":"0","funding_zscore":"0","oi_delta":"0","oi_delta_pct":"0","mid_price":"0","last_trade_price":"42000.50","trade_count":1,"volume":"0.0123","book_usable":false}}
{"symbol":{...},"interval":"1s","window_open_ns":1700000001000000000,"window_close_ns":1700000002000000000,"values":{...,"cvd":"0.0123","cvd_delta":"0","oi_delta":"0.000","last_trade_price":"42000.50","trade_count":0,"volume":"0","book_usable":false}}
{"symbol":{...},"interval":"1s","window_open_ns":1700006400000000000,"window_close_ns":1700006401000000000,"values":{...,"cvd":"-0.4877","cvd_delta":"-0.5","trade_imbalance":"-1","last_trade_price":"42100.00","trade_count":1,"volume":"0.5","book_usable":false}}
{"symbol":{"venue":"hyperliquid","base":"BTC","quote":"USD","market_type":"LINEAR_PERPETUAL","native_symbol":"BTC"},"interval":"1s","window_open_ns":1700006460000000000,"window_close_ns":1700006461000000000,"values":{...,"cvd":"0.1","cvd_delta":"0.1","trade_imbalance":"1","last_trade_price":"42099.00","trade_count":1,"volume":"0.1","book_usable":false}}
# stderr:
{"events":13,"bars":4,"symbols":2,"interval":"1s"}
```

- 输入 `fixtures/p5/sample_events.jsonl` 共 13 条 `EventEnvelope`（覆盖 snapshot/delta/trade/funding/candle/connection_state/gap/open_interest/liquidation/instrument_metadata，两个 venue）；输出 4 个 bar（binance 3 个、hyperliquid 1 个），`symbols=2`。
- 第 1 个 bar 展示「bar 内累计值保留 + gap 后失效」语义：该 bar 内 0.1s 的 snapshot 与 0.2s 的 delta 累计出 `ofi=2.25`、`multi_level_ofi=5.75` 与深度回撤 `liquidity_withdrawal≈0.1944`，随后 0.6s 的显式 `GapEvent` 使 book 失效；到 bar 收盘时 `book_usable=false`、`obi`/`depth_imbalance`/`microprice`/`spread`/`mid_price` 为 0，而 bar 内已累计的 OFI 不回滚。`cvd` 跨 bar 延续（0.0123 → 0.0123 → -0.4877），`last_trade_price` 在无成交 bar 沿用上值（42000.50）。
- 该样例与 Python 绑定测试 `test_fixture_stream_matches_batch` 使用同一文件，校验流式与批量结果一致。

## 5. 口径与限制

- **单机单次样本**：Apple M1 Pro / macOS 26.5.2，未隔离 CPU/后台负载；跨机器、跨 Rust 版本数值会不同。
- **输入规模**：bench 为单 symbol、1000 事件、1 秒内 1ms 间隔；未覆盖多 symbol 混合、100ms 极细周期（1000 事件约 0.1s，跨 10 个 bar）、跨所 pair 与大数据量内存增长。多 symbol 时 `close_due_bars` 每事件扫描全部 symbol 状态（O(symbols)），symbol 数量大时需优化（见 `docs/p5/TODO.md`）。
- **trade 流的价格取值**：bench 的 trade 价格在 50000.0–50000.9 内循环、数量恒为 0.5，与真实成交分布不同；`Decimal::ln` 的行取决于价格量级而非差值，复杂度基本稳定。
- **无持久化/序列化**：bench 不含 `FeatureBar` 的 JSON 序列化、Parquet 落盘或 IPC 传输成本（CLI 示例中的 `to_string` 未计入 Criterion 基准）；特征落盘属 P5-TODO。
- **Decimal 语义**：`rust_decimal::Decimal` 为 96-bit 固定精度（≈28–29 位有效数字），`ln`/`sqrt` 为高精度实现但非任意精度；极端大/小数值仍受 Decimal 上限约束（checked 运算会返回 `Arithmetic` 错误）。基准未覆盖错误路径。
