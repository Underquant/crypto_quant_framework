# risk/ — 风控模块

本目录提供两层风控：

1. **`dashboard_risk_gate.py`** — 仅服务 `web_dashboard` 调仓/改参数写路径的窄范围风控（kill
   switch、单笔/总额名义金额上限、日内亏损限额、仓位差异计算）。**不要**把它当作唯一的风控层：
   它自己的模块文档已经写明这一点。
2. **`general_risk_gate.py`**（本次交付新增）— 通用、可组合的风控检查链，覆盖仓位/杠杆上限、
   单笔订单金额、行情陈旧度、永续合约保证金率/强平距离/资金费率约束、日内亏损限额、全局 kill
   switch。任何直接调用 `execution.order_executor.SqliteOrderExecutor`（不经过看板）的策略，
   现在默认也会经过这条链——见下文“与执行器的集成”。

`risk/interfaces.py` 定义所有检查项的抽象契约（`RiskCheckResult`、各个 `*Check` 抽象类、组合用
的 `OrderRiskContext`/`RiskRule`），`general_risk_gate.py` 提供默认实现。

## 风控检查项一览

| 检查 | 实现 | 可配置参数（`GeneralRiskLimits`） | 默认值 | 适用范围 |
|---|---|---|---|---|
| 全局停止（kill switch） | `KillSwitchRule` | 无（复用共享开关，见下） | — | 全部 |
| 日内最大亏损 | `DailyLossLimitRule` | `daily_loss_limit` | 1000 | 全部 |
| 行情陈旧度 | `MarketDataStalenessRule` | `max_market_data_staleness_seconds` | 30 秒 | 全部 |
| 单笔订单名义金额上限 | `OrderNotionalLimitRule` | `max_order_notional` | 2000 | 全部 |
| 单品种持仓上限（名义金额/数量） | `SymbolPositionLimitRule` | `max_position_notional_per_symbol`、`max_position_quantity_per_symbol` | 5000 / 不限 | 全部 |
| 账户总敞口上限 | `AccountNotionalLimitRule` | `max_account_notional` | 20000 | 全部 |
| 杠杆上限 | `LeverageLimitRule` | `max_leverage` | 5x（且永不松于交易所自身 `max_leverage`） | 仅永续 |
| 保证金率安全边际 | `MarginRatioRule` | `min_margin_ratio` | 0.15 | 仅永续，**见下方已知限制** |
| 强平距离安全边际 | `LiquidationDistanceRule` | `min_liquidation_distance_ratio` | 0.10 | 仅永续，**见下方已知限制** |
| 资金费率约束（可选） | `FundingRateRule` | `max_abs_funding_rate_to_open` | 关闭（`None`） | 仅永续，唯一"数据缺失时放行"的检查 |

每条规则都是 `risk.interfaces.RiskRule` 的一个实例，`GeneralRiskGate` 只是按顺序执行这组规则、
第一个失败就返回——不是一个写死的大函数。任何部署都可以传入自己的 `rules=[...]` 列表替换默认
组合（`build_default_rules`）。

`None` 表示"运营方主动选择关闭此项检查"，与"数据缺失"是两个概念——数据缺失时，除
`FundingRateRule` 外，每条规则都保守拒绝，绝不因为"不知道"就默认放行。

## ⚠️ 已知限制（必须阅读）：保证金率 / 强平距离检查依赖的数据质量

`DELIVERY_NOTES.md`（§3e）和三个交易所适配器自己的 README 已经披露：
`core.contract.PerpetualDetails.maintenance_margin_rate` / `liquidation_fee_rate` 在 Binance、
Bybit、Hyperliquid 三个适配器里都是**扁平占位常量**，不是真实的、按名义金额分档的交易所数据。

本次交付**没有掩盖这一点**，具体做法：

* **`MarginRatioRule` 从不从这些占位常量推导保证金率。** 它只校验调用方通过
  `OrderRiskContext.margin_ratio` 传入的真实保证金率。如果没有传（目前没有任何适配器提供这个实
  时字段），该规则返回"无法评估"并**保守拒绝**——绝不假设"没有数据"等于"安全"。
  一旦某个适配器未来真的实现了读取交易所实时保证金率的接口，调用方只需要把它填进
  `OrderRiskContext.margin_ratio`，这条规则不用改。
* **`LiquidationDistanceRule` 使用 `Position.liquidation_price`**，而不是从占位的维持保证金率常
  量反推强平价。多个适配器（`adapters/binance/futures_trading.py`、`adapters/bybit/trading.py`、
  `adapters/hyperliquid/trading.py`）对一个**真实持仓**确实是直接读取交易所返回的
  `liquidationPrice`/`liquidationPx` 字段，而不是用占位常量计算出来的——所以这条检查在有真实持
  仓数据时相对可信。但当 `liquidation_price` 为 `None`（无持仓、现货、或某个适配器/mock 从未设
  置该字段）时，本规则同样保守拒绝，不会放行。

**结论：**
- 强平距离检查可以依赖——但前提是 `Position.liquidation_price` 来自交易所真实返回，而不是任何
  占位计算。
- 保证金率检查**目前无法依赖**用于真实保证金保护，因为还没有任何代码路径填充真实的
  `margin_ratio`。在适配器补上真实的、分档的保证金数据接口（或交易所实时保证金率字段）之前，这
  条检查会对所有永续订单返回"无法评估，拒绝"，这是预期行为，不是 bug。
- 不要试图通过把 `min_margin_ratio` 设为 `None` 来"修复"这个问题——那只是关闭检查，不会让它变
  得可靠；真正的修复是给适配器接上真实数据源。

## 全局开关（kill switch）

`GeneralRiskGate` 本身不持有/不读取 kill switch 状态——`OrderRiskContext.trading_halted` 由调用
方注入。在 `execution/risk_gate.py` 里，`GeneralRiskGateApprover` 通过
`execution.kill_switch.is_halted(conn)` 读取同一个共享 SQLite `config` 键
（`dashboard_risk_limits.trading_halted`），`DashboardRiskGateApprover` 也读取这同一个键。两者永
远看到同一个布尔值，不存在"看板显示已停止、但执行器直连路径没停"的不一致——它们本来就是同一
份状态。

`GeneralRiskLimits`（新增的 `general_risk_limits` 配置键）**故意没有自己的 `trading_halted` 字
段**，避免出现第二份、可能漂移的开关状态。

## 与执行器的集成

在本次交付之前，`execution.order_executor.SqliteOrderExecutor` 唯一可用的"真正会拒绝"风控是
`DashboardRiskGateApprover`（只检查看板那几项），或者测试专用的 `AlwaysApprove`。任何不经过看板、
直接对接执行器的策略，实际上只受这两者之一约束。

现在：

* `execution/risk_gate.py` 新增 `GeneralRiskGateApprover`（运行 `GeneralRiskGate` 全链）、
  `CompositeRiskApprover`（按顺序运行多个 approver，第一个拒绝就返回）、以及
  `default_combined_approver(exchange)` —— 组合"通用链 + 看板专用检查"，是**推荐的默认构造方
  式**。
* `RiskApprover.approve()` 新增可选的 `context: RiskApprovalContext` 参数，承载仓位、杠杆、合约
  规格、行情时间戳、保证金率、资金费率等额外数据；不传时各条规则按"数据缺失"的保守策略处理（见
  上文）。
* `execution.interfaces.OrderExecutor.execute()` / `SqliteOrderExecutor.execute()` 新增可选的
  `risk_context: RiskApprovalContext` 参数，透传给 `risk_approver.approve()`。两处新增参数都是可
  选、默认 `None`，不破坏任何现有调用方。
* `web_dashboard/backend/rebalance_service.py`、`observability/diagnostics.py` 已更新为使用
  `default_combined_approver`，并在调用 `executor.execute()` 时附带
  `RiskApprovalContext(market_data_timestamp=Timestamp.now())`——这是合法的，不是绕过陈旧度检
  查：该次请求本来就同步地刚刚取到这个参考价，"现在"确实就是它的真实新鲜度，不是伪造的。

换句话说：风控检查现在是一组可插拔、可组合的规则（`RiskRule` 列表），不是单一硬编码函数；执行
器默认跑的也不再只是看板那几项窄范围检查。

## 测试

`tests/test_general_risk_gate.py` 覆盖本文档列出的每一类检查的通过/拒绝边界值（含精确等于阈值
的边界用例），以及 `GeneralRiskGate` 组合链的"第一个失败即返回"行为和配置序列化往返。

**如实披露执行情况**：本沙箱的 Python 工具无法通过 `sys.path`/`importlib` 解析本项目自身的包布
局（与 `DELIVERY_NOTES.md`、`execution/README.md` 中记录的、影响本项目所有测试文件的限制完全
相同）。延续 `tests/test_dashboard_risk_gate.py` 已经建立的做法：本次交付在撰写测试前，先把
`risk/interfaces.py` + `risk/general_risk_gate.py` 的源码做了依赖剥离（只删掉几行
`from core.* import` —— 这些导入只用于类型标注，运行时用手写的、字段一一对应的替身
dataclass 代替），拼成一个独立脚本，在本沙箱里**真实执行**了这份算法代码，逐条验证了本文件列出
的每一个检查、每一个边界值。该过程发现并修复了一个真实 bug（`AccountNotionalLimitRule` 在按
`positions_by_symbol` 遍历账户总敞口时，错误地从 `context.position_before` 而不是遍历变量本身
取当前符号的持仓来计算成交后数量——两个字段调用方很容易填得不一致）。`tests/
test_general_risk_gate.py` 里的用例与这次真实验证逐一对应；但该文件本身使用的是本项目真实的包
路径（`from risk.general_risk_gate import ...` 等），尚未在**这个**沙箱里以 `pytest
tests/test_general_risk_gate.py` 的形式跑过——请在有本项目依赖、包路径正常的开发环境里跑一遍确
认，和本项目其它测试文件的现状完全一致，不是这次新引入的缺口。

`risk/dashboard_risk_gate.py` 的两处数值比较重构为调用 `risk.interfaces.exceeds_limit`/
`breaches_daily_loss` 后，同样用相同的方法重新验证了一遍其既有测试用例（含一个新增的"恰好等于
上限"边界用例），确认行为未变。
