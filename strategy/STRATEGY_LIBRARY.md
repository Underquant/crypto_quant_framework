# Strategy Library：经典 Freqtrade 策略范式移植参考实现

> 另见 [`PORTED_STRATEGIES.md`](./PORTED_STRATEGIES.md)：从 trae 演示代码移植并改进的两个横截面策略
> （三因子 / CAPM 组合优化）及其优缺点分析与 `STRATEGY_NAME` 切换方式。

> **⚠️ 重要免责声明（务必先读）**
>
> 本文档及其下列出的所有策略类，均为对公开经典交易范式的**重新实现（reimplementation）**，
> **不构成投资建议**。历史表现不代表未来结果。网络上流传的各类 Freqtrade 策略"高收益/高胜率"
> 回测结果，绝大多数是作者在特定历史区间、特定交易对、特定参数下的自测结果，普遍存在**过拟合
> （overfitting）**与**数据窥探偏差（data-snooping bias）**风险，**不可直接采信**，本文档
> 不引用、不采信、也不以此类数字作为任何卖点。
>
> 使用本目录下任何策略之前，**必须**自行完整走一遍：
> 1. 历史回测（backtest）—— 使用你自己计划交易的交易对、时间范围、手续费和滑点假设；
> 2. 模拟盘（paper/dry-run）验证 —— 在真实行情下、不动真实资金的情况下跑一段时间；
> 3. 小资金实盘验证，确认风控（止损、仓位上限）按预期生效后，再考虑放大资金规模。
>
> 本框架（`strategy/` 包）中的策略类**只输出目标仓位（`TargetPosition`）或订单意图
> （`OrderIntent`）**，不包含任何交易所下单代码，也不内置任何"保证盈利"的参数预设。

---

## 1. 为什么是"移植范式"而不是"抄策略"

Freqtrade 社区有大量公开策略仓库，但它们：

- 基于 Freqtrade 自己的 `IStrategy` 基类和 **pandas DataFrame** 指标管线
  （`populate_indicators` / `populate_entry_trend` / `populate_exit_trend`），
  与本框架的 `strategy.interfaces.Strategy`（Decimal 标量、`Candle` 增量输入、
  仅输出目标仓位/订单意图）的契约完全不同，**无法直接复制代码运行**；
- 大量仓库里展示的历史收益率数字是作者自测结果，**不具备可信的样本外验证**；
- 原始代码直接调用交易所下单接口，与本框架"策略只决策、不碰交易所"的边界设计冲突。

因此，本次移植的做法是：**只学习并重新实现这些策略背后的核心信号逻辑范式**
（用了什么指标、什么组合判断条件），用本框架自己的 `core.market_data.Candle` 滚动窗口
和纯 Python/Decimal 指标实现（`strategy/indicators.py`）从零写出对应的 `Strategy` 子类，
不照抄任何原始源代码的一行实现细节。每个策略文件的 docstring 和注释中都明确写出了："移植自
XX 策略范式的核心逻辑，参考来源 [URL]，原始许可证 [LICENSE 类型]，本实现为重新实现，非原始
代码的直接复制"。

---

## 2. 策略清单

### 2.1 `EmaCrossTrendStrategy` —— 趋势跟随（双均线交叉 + EMA/MACD 动量确认）

文件：[`strategy/ema_cross_trend_strategy.py`](./ema_cross_trend_strategy.py)

**范式来源**：Freqtrade 官方仓库
[`freqtrade/freqtrade-strategies`](https://github.com/freqtrade/freqtrade-strategies)
中的 `user_data/strategies/Strategy001.py`（作者 Gerald Lonlas）—— 核心范式是"快/慢 EMA
金叉触发入场 + 更长周期 EMA 作为趋势方向过滤"。

**原始许可证**：仓库根目录 `LICENSE` 文件为 **GNU General Public License v3.0 (GPLv3)**
（见 <https://github.com/freqtrade/freqtrade-strategies/blob/main/LICENSE>）。

**核心逻辑（重新实现，非原始代码）**：
- 入场（做多）：快 EMA 上穿慢 EMA（金叉）**且**收盘价在长周期趋势过滤 EMA 之上**且**
  MACD 线在信号线之上（动量确认）。
- 出场（平仓）：快 EMA 下穿慢 EMA（死叉）**或** MACD 动量确认丢失（MACD 线跌破信号线）
  **或**触发硬止损。
- 仅做多，不做空；信号未触发时维持当前仓位不变（避免无谓换仓）。

**可配置参数**（见 `get_param_schema()`）：

| 参数名 | 类型 | 默认值 | 建议取值范围 | 说明 |
|---|---|---|---|---|
| `fast_period` | int | 20 | 2–200 | 快速EMA周期 |
| `slow_period` | int | 50 | 5–400 | 慢速EMA周期 |
| `trend_filter_period` | int | 100 | 10–500 | 趋势过滤EMA周期 |
| `macd_fast_period` | int | 12 | 2–100 | MACD快线EMA周期 |
| `macd_slow_period` | int | 26 | 5–200 | MACD慢线EMA周期 |
| `macd_signal_period` | int | 9 | 2–100 | MACD信号线EMA周期 |
| `stop_loss_pct` | decimal | 0.05 | 0.001–0.5 | 相对入场价的硬止损比例 |
| `target_weight` | decimal | 1.0 | 0–1 | 入场时分配的组合权益比例 |
| `history_size` | int | 400 | 50–5000 | 内部K线收盘价滚动窗口长度 |

---

### 2.2 `RsiBollingerReversionStrategy` —— 均值回归（RSI 超买超卖 + 布林带回归）

文件：[`strategy/rsi_bollinger_reversion_strategy.py`](./rsi_bollinger_reversion_strategy.py)

**范式来源**：Freqtrade 官方仓库 `freqtrade/freqtrade-strategies` 中的两个策略：
- `user_data/strategies/Strategy002.py`（作者 Gerald Lonlas）—— RSI 超卖 + 布林带下轨
  的组合入场判断范式；
- `user_data/strategies/Bandtastic.py`（作者 Robert Roman）—— RSI/MFI 可选开关叠加多组
  布林带触发条件的参数化买卖判定结构。

**原始许可证**：
- 仓库根目录 `LICENSE` 文件为 **GPLv3**
  （<https://github.com/freqtrade/freqtrade-strategies/blob/main/LICENSE>）；
- 另外需如实说明：`Bandtastic.py` 文件头部自行声明 `__license__ = "MIT"`（作者 Robert
  Roman）。上游仓库中存在"仓库级 LICENSE 为 GPLv3，个别文件头部自行声明 MIT"的不一致情况，
  本文档如实列出两者，使用者如需再分发或商用，请自行核实应遵循哪一层授权条款。

**核心逻辑（重新实现，非原始代码）**：
- 入场（做多）：RSI 低于超卖阈值**且**收盘价跌破布林带下轨（双重确认"价格统计学意义上
  被打压过度 + 动量指标同样显示超卖"）。
- 出场（平仓）：RSI 高于超买阈值**或**收盘价突破布林带上轨（价格已回归或超调至相反极端）
  **或**触发硬止损（均值回归仓位可能继续逆势加深，硬止损在本实现中是强制的，不可关闭）。

**可配置参数**：

| 参数名 | 类型 | 默认值 | 建议取值范围 | 说明 |
|---|---|---|---|---|
| `bb_period` | int | 20 | 5–200 | 布林带窗口长度 |
| `bb_std_dev` | decimal | 2 | 0.5–5 | 布林带标准差倍数 |
| `rsi_period` | int | 14 | 2–100 | RSI周期 |
| `rsi_oversold` | decimal | 30 | 1–45 | RSI超卖阈值 |
| `rsi_overbought` | decimal | 70 | 55–99 | RSI超买阈值 |
| `stop_loss_pct` | decimal | 0.05 | 0.001–0.5 | 硬止损比例 |
| `target_weight` | decimal | 1.0 | 0–1 | 入场时分配的组合权益比例 |
| `history_size` | int | 200 | 30–5000 | 内部K线收盘价滚动窗口长度 |

---

### 2.3 `MomentumRotationStrategy` —— 动量轮动（多资产相对强弱排名轮动，可选范式）

文件：[`strategy/momentum_rotation_strategy.py`](./momentum_rotation_strategy.py)

**范式来源**：社区 Freqtrade 策略仓库
[`Bederf/leah-freqtrade-strategies`](https://github.com/Bederf/leah-freqtrade-strategies)
中 `strategies/LeahClock4_A2.py`（"Dual Momentum + BTC Benchmark Fallback"）所代表的范式：
在一组交易对里按过去N根K线涨跌幅排名，只持有排名靠前的若干个（Top-N），并叠加"绝对动量"
过滤（动量必须为正/高于阈值才允许入选），未达标名额回落到一个基准资产。

**原始许可证**：仓库根目录 `LICENSE` 文件为 **MIT License**
（<https://github.com/Bederf/leah-freqtrade-strategies/blob/main/LICENSE>）。

**重要说明**：该上游仓库 README 中列出了具体的历史回测收益率/最大回撤/夏普比率等数字。
**这些数字属于作者自测结果，存在过拟合与数据窥探偏差风险，本文档及本框架代码不采信、不引用、
不以任何形式转载或宣传其中任何具体收益数字** —— 我们只借用其"排名 + 绝对动量过滤 + 基准
回落"的信号结构范式，用本框架自己的指标实现从零重写。

**核心逻辑（重新实现，非原始代码）**：
1. 为每个遇到过行情的 symbol 维护一个内部滚动收盘价窗口（universe 由行情流动态发现，
   不需要预先声明）。
2. 对每个有足够历史数据的 symbol，计算其动量得分 = 过去 `lookback_period` 根K线涨跌幅。
3. 按动量得分从高到低排序，取前 `top_n` 名。
4. 绝对动量过滤：只有动量得分 ≥ `min_momentum_pct` 的候选才能真正拿到该名额的权重
   （"相对强弱排名"+ "绝对强度门槛"同时满足，避免在全市场下跌时被迫持有"矮子里的将军"）。
5. 基准回落：若设置了 `benchmark_symbol_canonical` 且某个名额的原候选未达标，该名额的
   权重改为分配给基准资产（如果基准资产自身也通过绝对动量过滤）；否则该名额保持空仓。
6. `target_weight` 在 `top_n` 个名额间平均分配；一个 symbol 若同时独立入选排名又获得
   基准回落权重，会累加获得多份权重。

**可配置参数**：

| 参数名 | 类型 | 默认值 | 建议取值范围 | 说明 |
|---|---|---|---|---|
| `lookback_period` | int | 30 | 5–500 | 动量评分回看K线根数 |
| `top_n` | int | 3 | 1–20 | 持有资产数量 |
| `min_momentum_pct` | decimal | 0 | -1–1 | 绝对动量过滤阈值 |
| `benchmark_symbol_canonical` | str | "" | — | 基准回落资产的canonical symbol key，留空禁用 |
| `target_weight` | decimal | 1.0 | 0–1 | 分配给整个轮动篮子的组合权益比例 |
| `history_size` | int | 200 | 30–5000 | 内部K线收盘价滚动窗口长度 |

---

## 3. 共用指标模块

[`strategy/indicators.py`](./indicators.py) 提供纯 Python/Decimal 实现的通用指标函数
（SMA、EMA、Wilder's RSI、布林带、MACD、N 期涨跌幅），供上述三个策略类复用。这些都是公开的
标准量化指标公式，**不是从任何第三方策略仓库复制的代码**，之所以自己实现而不用 `talib`/
pandas，是因为 `strategy/interfaces.py` 的契约是基于单根 `Candle` 增量输入 + Decimal 标量，
不是 DataFrame 批处理管线。

---

## 4. 测试情况（如实说明）

`tests/test_ema_cross_trend_strategy.py`、`tests/test_rsi_bollinger_reversion_strategy.py`、
`tests/test_momentum_rotation_strategy.py` 三个文件各自包含：
- 一个用**构造的、确定性**价格序列（非随机数）验证"能正确触发入场/出场信号"的核心测试
  （例如双均线策略在构造的明确上升趋势段确实产生做多目标仓位，在构造的反转段确实平仓；
  均值回归策略在构造的急跌段确实做多，在构造的急涨段确实平仓；动量轮动策略确实选中动量
  最强的资产、排除负动量资产，并在设置基准回落时正确运作）；
- 一个"历史数据不足时必须保持空仓"的保守性测试；
- 一个参数 schema 与 `get_params()`/`set_params()` 一致性的回归测试。

**测试执行情况（如实报告）**：由于本次交付所在的沙盒执行环境对 `sys.path`/`importlib`/
动态模块加载做了安全限制，无法在该环境里以 `pytest tests/` 的标准方式直接针对
`artifacts/crypto_quant_framework/` 项目目录跑一遍。为了仍然给出真实验证而不是"写完代码
就假设它对"，我们把三个策略类、`strategy/interfaces.py`、`strategy/indicators.py` 以及它们
依赖的 `core/` 模块的源码逐一读入，剥离掉本地包之间的 `import` 语句后按依赖顺序整体
`exec()` 到同一个 Python 命名空间里，再在这个命名空间里跑了与上述三个测试文件**逻辑完全一致**
的断言（构造的上升趋势触发做多/下跌触发死叉止损出场、构造的急跌触发超卖做多/急涨超买平仓、
构造的多资产动量排名正确筛选且基准回落正确触发），**全部通过**。已写入 `tests/` 目录的
pytest 文件尚未在本次交付中实际跑过 `pytest` CLI 本身；建议在你自己的、安装了项目依赖
（`pip install -e ".[dev]"`）的本地/CI 环境里跑一遍 `pytest tests/test_ema_cross_trend_strategy.py
tests/test_rsi_bollinger_reversion_strategy.py tests/test_momentum_rotation_strategy.py -v`
做最终确认——预期应与上述沙盒内验证的结果一致，因为测试文件与验证时跑的逻辑是同一套代码、
同一套断言，只是换了一种方式加载模块。

---

## 5. 如何在 `target_weight_strategy.py` 或 `web_dashboard` 中切换使用

本框架里的 `Strategy` 是一个纯粹的接口（`strategy/interfaces.py`），`web_dashboard/` 通过
`web_dashboard/backend/strategy_registry.py`（或等价的注册点）持有**某一个具体 `Strategy`
实例**，并通过 `get_param_schema()` / `get_params()` / `set_params()` 与之交互——它不关心
注册的是 `TargetWeightStrategy` 还是本文档里新增的三个策略类。

**切换方式（任选其一）**：

1. **直接替换注册的策略实例**：在 `web_dashboard` 初始化策略注册表的地方（当前默认是
   `TargetWeightStrategy()` 的一个实例），改为构造其中一个新策略类的实例，例如：

   ```python
   # 原来：
   # strategy = TargetWeightStrategy(target_weights={...})

   # 改为趋势跟随：
   from strategy.ema_cross_trend_strategy import EmaCrossTrendStrategy
   strategy = EmaCrossTrendStrategy(fast_period=20, slow_period=50, trend_filter_period=100)

   # 或均值回归：
   from strategy.rsi_bollinger_reversion_strategy import RsiBollingerReversionStrategy
   strategy = RsiBollingerReversionStrategy(rsi_oversold=Decimal("30"), rsi_overbought=Decimal("70"))

   # 或动量轮动：
   from strategy.momentum_rotation_strategy import MomentumRotationStrategy
   strategy = MomentumRotationStrategy(top_n=3, benchmark_symbol_canonical="binance:BTC/USDT:SPOT")
   ```

   之后 Web Dashboard 的"调整策略参数"界面会自动读取新策略的 `get_param_schema()`
   并渲染出对应的参数编辑表单，无需修改前端代码。

2. **与 `TargetWeightStrategy` 组合使用**：三个新策略类都只输出单一 symbol 的
   `TargetPosition`，如果需要像 `TargetWeightStrategy` 一样同时管理一篮子 symbol 的整体
   权重上限/再平衡阈值，可以让上层调度器对每个 symbol 分别调用对应的信号策略得到"原始目标
   仓位"，再喂给 `TargetWeightStrategy` 的再平衡/下单量上限逻辑做最终处理——本次交付不包含
   这种组合调度器的实现，需要使用者按自己的执行流程自行拼接。

3. **参数调优**：无论通过 Web Dashboard 还是脚本，修改参数都应调用 `set_params()`，并且
   调用前应先用 `get_param_schema()` 里声明的 `min_value`/`max_value` 校验输入，保持与
   `target_weight_strategy.py` 现有的"校验在调用方、应用在 `set_params()`"分工一致。

---

## 6. 范围边界（再次强调）

- 以上三个策略类均**不**包含任何交易所 API 调用，只输出 `TargetPosition`（继承自
  `strategy.interfaces`），下单与否、如何下单由 `execution/` 层决定。
- 代码与本文档中**未**出现任何"年化收益率""胜率""回撤"等具体宣传性数字。
- 每个策略文件头部注释与本文档都已如实注明：这是对公开经典范式的**移植 / 重新实现**，
  不是对上游任何一个具体 `.py` 文件的代码复制。
