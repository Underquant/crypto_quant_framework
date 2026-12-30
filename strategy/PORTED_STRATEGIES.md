# 移植策略：三因子横截面 & CAPM 组合优化

> 两个策略均从用户提供的 trae 演示代码**重新实现**并移植到本框架的 `Strategy` 接口，
> 只输出 `TargetPosition`（目标仓位），不含任何交易所 SDK / API Key / 下单代码。
> 本文仅做代码与逻辑层面的优缺点分析，**不构成投资建议**；上线前必须自行完成
> 历史回测、样本外验证、模拟盘与小额实盘验证。

来源文件：
- `/Users/wen/Code/trae/三因子加密货币交易策略.py` → `strategy/three_factor_strategy.py`（`ThreeFactorStrategy`）
- `/Users/wen/Code/trae/bybit_demo.ipynb` → `strategy/capm_optimizer_strategy.py`（`CapmOptimizerStrategy`）

---

## 1. 原策略优缺点分析

### 1.1 三因子加密货币交易策略（Nautilus / Bybit Demo）

**思路**：6 个 USDT 永续（BTC/ETH/SOL/ADA/XRP/DOGE）按 1 秒中价滚动窗口打分，
`beta_btc × 0.3 + alpha_excess × 0.5 + size_mc × (-0.2)`，做多前 3、做空后 3，
总杠杆 2 倍，60 秒再平衡，含止损/止盈与下单冷却。

**优点**
- 市场中性多空结构，因子分解清晰、参数集中；
- 用 `(bid+ask)/2` 中价而非最新成交价，减少噪声；
- `allow_orders=False` 默认 dry-run，有冷却与最小成交额过滤。

**主要缺陷**
| # | 问题 | 后果 |
|---|---|---|
| 1 | `beta_btc = latest_btc_return` 对所有币种是**同一个常数** | 横截面排序时常数项完全抵消，所谓 beta 因子实际是死因子 |
| 2 | `alpha_excess` 只用**最近 1 秒**收益 | 信噪比极低，60 秒调仓换手与手续费极高（Bybit taker 往返约 0.11%） |
| 3 | `size_mc` 用市值**原始值**做 z-score，且默认 `market_caps={}` 时全填 1e9 | 完全由 BTC 市值主导；未配置时该因子恒为 0 |
| 4 | `MidPriceWindow.frame()` 用 timestamp 作 dict key + `ffill().dropna(how="any")` | 同时间戳样本被覆盖、任一币种滞后即整行丢弃；`lookback` 实际未参与打分 |
| 5 | `entry_price` 来自「持仓出现后第一次观测到的中价」 | 进程重启后已有持仓会把当前价当入场价，止损失效 |
| 6 | 再平衡后每个后续 tick 都重算 delta，仅靠 0.25s 冷却 | 未检查在途订单，易重复下单/抖动 |
| 7 | `build_bybit_node` 直接读环境变量密钥、无统一风控/审计/对账 | 与本框架的风控边界冲突 |

### 1.2 Bybit Demo Notebook（CAPM + PyPortfolioOpt）

**思路**：按 24h 成交额取前 30 个 USDT 永续，拉 1h K 线 200 根，以前 10 币种等权收益作市场组合，
用 CAPM 预期收益 + Ledoit-Wolf 收缩协方差做 `max_sharpe` / `min_volatility` 多空优化（`weight_bounds=(-1,1)`），
再用 ccxt 下限价单调仓。

**优点**
- 有协方差收缩（Ledoit-Wolf）意识，比样本协方差稳定；
- 以流动性筛选 universe，并以等权 Top10 作为市场代理；
- `FuturesPositionRebalancer` 覆盖了开/平/反手/加减仓等状态。

**主要缺陷**
| # | 问题 | 后果 |
|---|---|---|
| 1 | `for i in range(50, 200)` 扫描窗口并按样本内期望收益挑最优 | 典型样本内过拟合 / 数据窥探偏差，无样本外验证 |
| 2 | `weight_bounds=(-1,1)` + 30 币种，无总杠杆/净敞口/集中度约束 | 多空绝对权重之和可远大于 1，保证金与爆仓风险不可控 |
| 3 | 优化目标无换手惩罚、`clean_weights(cutoff=0.01)` 后直接下单 | 每次调仓换手大，手续费/滑点吞掉收益 |
| 4 | `unstack` 后未做严格时间戳对齐与 NaN 处理 | 不同币种采样时间错位时协方差矩阵失真 |
| 5 | `contracts` 未乘 `contractSize`、精度用 `precision['amount']` 小数位代替 `qtyStep` | 下单数量与真实持仓口径不一致；挂单价为被动 bid/ask 且无撤单/成交确认 |
| 6 | Notebook 内硬编码 API Key、代理、且直接下单 | 违反密钥不落盘、策略不直连交易所的安全边界 |

> 注：notebook 中 `frequency=24*365` 对 1h 收益的年化换算是**正确**的；真正的问题在于
> `risk_free_rate=0.0437` 与优化器输入单位的混用风险、样本内挑窗口、以及完全缺失的成本与杠杆约束。

---

## 2. 移植后的改进

### 2.1 共用底座 `strategy/cross_sectional_state.py`
- `CrossSectionalHistory`：有界时间戳价格窗口，**严格取所有币种时间戳交集**对齐，拒绝乱序样本；
- 纯 Python 统计工具：均值、样本标准差、收缩 beta、横截面 z-score（±3 winsorize）、美元中性多空归一化；
- 不引入 pandas / scipy / pypfopt / ccxt 依赖。

### 2.2 `ThreeFactorStrategy`（`three_factor_v1`）
1. **真正的 beta 因子**：每币对 BTC 的滚动 OLS beta（向 1.0 收缩 `beta_shrinkage`）× BTC 风险调整趋势 `clamp(mean(r_btc)/std(r_btc), -2, 2)`；
2. **多周期残差 alpha**：`mean(r_i - beta_i·r_btc) / (stdev(residual) + eps)`，即信息比率，替代原来的 1 秒收益；
3. **对数市值因子**：`-zscore(log(mcap))`，且仅在至少 2 个不同市值且全覆盖时启用，否则自动把权重并入 alpha（不再静默填 1e9）；
4. **风险与换手控制**：美元中性、`max_gross_leverage`、`max_single_weight`、`weight_damping`、`rebalance_interval_seconds`；
5. **真实止损/止盈**：直接读 `Position.entry_price`（重启安全），触发即目标清零；
6. **现货保护**：输出 `TargetPosition` 时负目标截断为 0；全部参数经 `get_param_schema()` 暴露给看板编辑。

### 2.3 `CapmOptimizerStrategy`（`capm_optimizer_v1`）
1. 复用本仓库 `portfolio_optimization.stats.estimate_mean_cov`（自动收缩 + 正定性校验）与 `qp_backend.solve_max_sharpe / solve_min_variance`；
2. **CAPM 预期收益单期化**：年化 `risk_free_rate` 除以 `periods_per_year`，beta 向 1 收缩、mu 向 0 收缩（`mu_shrinkage`），不再混用单位；
3. **固定窗口，不做样本内扫描**；样本数不足 `min_history_bars` 或协方差不可逆时保持原有权重/空仓；
4. **约束后处理**：`max_single_weight` 截断、`net_exposure_target` 净敞口（默认 0 美元中性）、`max_gross_leverage × gross_utilization` 总敞口、`weight_damping` 与 `min_weight_drift` 换手抑制；
5. 优化诊断（收缩强度、样本数、单期无风险利率、权重 L1 漂移）保存在 `last_diagnostics` 便于审计。

### 2.4 框架接线
- `web_dashboard/backend/strategy_registry.py`：通过 `STRATEGY_NAME` 选择策略，各自独立保存参数
  （`strategy_params:<name>`）与最新目标权重（`strategy_target_weights:<name>`）；
- 进程内复用策略实例（`_LIVE_STRATEGY`），使 `auto_trader` 每周期加载策略时滚动历史不丢失；
- `execution/auto_trader.py` 在 `compute_plan()` 末尾调用 `persist_target_weights()`，
  使独立进程的看板「持仓 vs 目标」面板显示同一套目标权重；
- 两个策略的 `target_weights` 字段与既有 `TargetWeightStrategy` 兼容，`auto_trader` / 风控 / 对账无需改动。

---

## 3. 使用方式

在项目根目录，通过环境变量选择策略（默认 `target_weight_v1`，保持向后兼容）：

```bash
# 改进版三因子（默认币种 universe 由 STRATEGY_EXCHANGE / STRATEGY_MARKET_TYPE 决定）
STRATEGY_NAME=three_factor_v1 \
STRATEGY_EXCHANGE=bybit STRATEGY_MARKET_TYPE=LINEAR_PERPETUAL \
DASHBOARD_API_TOKEN=<token> .venv/bin/uvicorn web_dashboard.backend.main:app --host 127.0.0.1 --port 8787

STRATEGY_NAME=three_factor_v1 \
STRATEGY_EXCHANGE=bybit STRATEGY_MARKET_TYPE=LINEAR_PERPETUAL \
AUTO_EXCHANGE=bybit AUTO_MARKET=perpetual AUTO_TRADER_ALLOW_LIVE=true \
  .venv/bin/python -m execution.auto_trader --once

# 改进版 CAPM 组合优化（默认 min_variance，可传 method=max_sharpe 调参）
STRATEGY_NAME=capm_optimizer_v1 ...
```

- 币种 universe 可在代码构造时传入 `symbols=[...]`，或通过环境变量 `AUTO_SYMBOLS=BTC/USDT,ETH/USDT,...` 覆盖
  `auto_trader` 的行情订阅列表；
- 三因子市值通过看板参数 `mcap:<canonical symbol>` 填入（不填则自动关闭 size 因子）；
- 所有参数均可在看板「策略参数」面板查看，经「预览 → 二次确认」修改，并受 Kill Switch 约束。

---

## 4. 已知限制与风险（务必阅读）

1. **策略状态是进程内内存**：`auto_trader` 重启后滚动历史清零，需要重新积累 `min_history_bars` 根对齐 K 线才会重新开仓；期间看板会显示上次持久化的目标权重，但不会发单。
2. **行情源必须是同周期对齐的 K 线**：本项目 `auto_trader` 默认只取最新报价（tick），需配置 `AUTO_CANDLE_INTERVAL`（如 `1h`）且 `AUTO_INTERVAL_SECONDS` 与之匹配，才能稳定积累多周期历史。不同步的采样会降低因子/协方差质量。
3. **CAPM 与均值方差优化对预期收益高度敏感**：`min_variance` 不依赖 mu，通常比 `max_sharpe` 稳健；`max_sharpe` 即使加了收缩与阻尼，样本外依然可能失效。
4. **未计入资金费率、滑点、保证金占用与强平**：多空永续组合在极端行情与资金费率累积下仍有风险；所有实际下单仍须经过本框架既有的风控闸门与对账服务。
5. **未做 walk-forward / 样本外回测**：本次移植只验证信号构造、约束与接口正确性（见 `tests/test_ported_strategies.py`），**不承诺任何收益表现**。
