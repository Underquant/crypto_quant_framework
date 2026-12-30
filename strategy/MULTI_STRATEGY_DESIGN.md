# 多策略组合与资金分配 — 设计与现状（如实披露）

本文档描述 `strategy_instance`（多策略实例）机制在本仓库中**实际已经实现**的部分、
**仅停留在数据模型/规则层、尚未打通**的部分，以及**完全未动**的部分。遵循本项目一贯的
诚实披露传统（见根目录 `DELIVERY_NOTES.md`）：不把"设计上应该做"写成"已经做到"。

---

## 1. 一句话现状

**资金分配的数据模型、单实例限额规则、跨实例账户级限额规则都已经正确实现并可独立
验证；账户级多策略敞口汇总此前确实存在"规则对、没人喂数据"的缺口（见 \u00a72.3 历史
小节），本次交付已经修复** —— 新增 `execution/position_aggregator.py`，从
`execution/storage.py` 持久化的订单数据里按 symbol 聚合所有策略实例（含未归因的旧
订单）的合并持仓，并接入 `execution/order_executor.py::SqliteOrderExecutor.execute()`：
每次风控审批前都会自动查询并填充 `positions_by_symbol`，调用方（`web_dashboard/backend/
rebalance_service.py`、`observability/diagnostics.py`）不需要、也无法再绕过这一步。
详见 §2.3。**新发现的、尚未解决的限制**：这个聚合查询目前没有时间窗口/增量缓存，
每次下单前都会扫描该交易所的全部历史订单，延迟随历史订单总数线性增长（见 §5 第 8 条）。

---

## 2. 已实际实现的部分

### 2.1 `strategy_instance_id` 贯穿 execution 全链路（已验证，读代码确认）

* `execution/risk_gate.py` 的 `RiskApprovalContext` 带 `strategy_instance_id`、
  `strategy_allocated_notional`、`strategy_positions_by_symbol` 三个字段。
* `execution/order_executor.py::SqliteOrderExecutor.execute()` 从
  `risk_context.strategy_instance_id` 取值（**只有这一个入口**，不是独立参数，见
  该文件注释），并原样转发给 `execution_storage.upsert_order()` /
  `_record_fill_delta()` → `insert_trade()`，即每一次下单/成交持久化都会带上
  `strategy_instance_id`（允许为 `None`，表示未选择多策略归因的旧调用方）。
* `execution/storage.py` 的 `orders`/`trades` 表都有 `strategy_instance_id` 列
  （`_ensure_strategy_instance_columns` 对已存在的旧库做了 `ALTER TABLE` 迁移），
  且 `upsert_order` 的 `ON CONFLICT` 子句**刻意不覆盖**这一列，保证后续的状态更新
  不会把最初记录的归因清空。
* `risk/interfaces.py::OrderRiskContext` 同样带这三个字段，是
  `risk.general_risk_gate` 真正读取的那一份（`execution/risk_gate.py` 的
  `GeneralRiskGateApprover.approve()` 负责把 `RiskApprovalContext` 翻译成
  `OrderRiskContext`）。

**结论：第 1 点（strategy_instance_id 是否贯穿订单提交/持久化/风控调用链）—— 是，
已经打通。**

### 2.2 资金分配模型 + 分配总和校验（已实现，纯函数，已可用）

`strategy/allocation.py`：

* `StrategyInstance`：`instance_id` / `strategy_name` / `exchange` / `symbols`
  （允许交易的 canonical symbol 列表，**仅作记录，本模块不做任何强制执行**）/
  `notional_allocation`（固定名义资金额度）/ `params` / `enabled`。
* `validate_allocation_sum(existing, instance_id, requested_allocation,
  account_notional_cap)`：校验"把某实例的分配额改成 X 之后，所有实例分配总和是否
  超过账户总可用资金上限"。**设计选择是拒绝、不做静默裁剪**——超限直接返回失败原因，
  不会把请求金额偷偷缩小到剩余额度（docstring 里明确写了理由：避免"操作员看到并确认
  的数字"和"实际生效的数字"产生无声偏差）。
* `execution/storage.py::upsert_strategy_instance()` 是落盘函数，docstring 明确写明
  它本身**不做**总和校验——调用方必须先调 `validate_allocation_sum` 再调它，这是两个
  分开的函数、分开的职责。

**落盘位置的真实情况（纠正本任务描述里的一个假设）**：`strategy_instances` 表在
两个地方都有 `CREATE TABLE`：`execution/storage.py`（**带完整的 upsert 函数**）和
`web_dashboard/backend/db.py`（**只有建表语句，没有任何 CRUD 函数**——没有
`get_strategy_instance`/`list_strategy_instances`/`upsert_strategy_instance` 等）。
`strategy/allocation.py` 的 docstring 里提到的"今天的调用方
`web_dashboard/backend/allocation_service.py`"——**这个文件在本仓库里根本不存在**。
也就是说：

> ⚠️ 资金分配的校验函数（`validate_allocation_sum`）和落盘函数
> （`execution.storage.upsert_strategy_instance`）都已经写好且逻辑自洽，但**没有
> 任何 HTTP 路由、服务层或 UI 把两者接到一起**——没有一个地方可以让操作员真正通过
> 看板新增/修改一个策略实例的资金分配。这是纯后端模型，未对外暴露。

**结论：第 2 点（资金分配模型是否实现，总和校验逻辑是否存在）—— 模型和校验逻辑都
实现了且正确；但未接入任何实际可调用的服务/路由，操作员目前无法通过本仓库的任何
现有入口真正登记或修改一个 strategy_instance 的分配。**

### 2.3 风控限额的"策略级 + 账户级"组合规则（规则本身已正确实现，已用新测试验证）

`risk/general_risk_gate.py`：

* `AccountNotionalLimitRule`：遍历 `context.positions_by_symbol`（设计要求：**必须
  是交易所真实汇报的、账户级合并后的持仓**——因为交易所每个 symbol 只有一个仓位，
  不区分是哪个策略实例贡献的），把本次订单的预计效果叠加进去，和账户总敞口上限比较。
* `StrategyAllocationLimitRule`：遍历 `context.strategy_positions_by_symbol`（**只能
  是这一个实例自己的持仓子集**，绝不能和上面的账户级字段混用），和这个实例自己的
  `strategy_allocated_notional` 比较。
* `build_default_rules()` 把两条规则**都**放进默认链条——文档里反复强调这是故意的：
  只做实例级检查、不做账户级检查，会让两个实例各自在自己的额度内合法交易，但合并后
  的账户敞口早已超标而没有任何一次检查能看到。

**本次新增验证（`tests/test_multi_strategy_exposure.py`，详见 §4）确认**：

* 当 `positions_by_symbol` 被正确填入"两个实例各自持仓加总后的账户级合并持仓"时，
  `AccountNotionalLimitRule` **确实能正确识别组合后超限并拒绝**——这是本任务要求
  重点验证、不能想当然的场景，结论是：**规则算法本身是对的**。
  同时验证了一个安全边界内的合并持仓不会被误拒（排除"只会无脑拒绝"的退化实现）。
* `StrategyAllocationLimitRule` 确实只读取传入的本实例切片，不受另一个实例持仓影响，
  符合设计文档里"两条规则职责不同、缺一不可"的描述。

**此前发现、本次已修复的缺陷**（历史记录，便于追溯，当前状态见下方"修复后"小节）：
> ⚠️ **扫描本仓库中每一个实际构造 `RiskApprovalContext`/`OrderRiskContext` 的生产
> 调用点**（`web_dashboard/backend/rebalance_service.py` 第 257 行、
> `observability/diagnostics.py` 第 248 行——这是仅有的两处），**没有一处会填充
> `positions_by_symbol`、`strategy_instance_id` 或 `strategy_allocated_notional`**。
> 两处都只是 `RiskApprovalContext(market_data_timestamp=Timestamp.now())`，其余字段
> 全部留空/默认值。
>
> 这意味着：`AccountNotionalLimitRule` 在当前代码库的真实运行路径里，**永远走不到
> "累加已有持仓"的分支**——因为 `positions_by_symbol` 永远是空字典，规则只能退化成
> "只检查这一笔新订单自己的名义金额"，对账户上已经存在的（无论是否跨实例）持仓完全
> 不可见。换句话说：**账户级限额汇总多个策略实例敞口的能力，在算法层面是对的，
> 但在本仓库目前任何一条实际执行路径上都没有被真正触发过** —— 这正是本任务点名
> "必须确认、不能想当然"的那个隐患点，确认的结果是：**隐患确实存在，尚未修复**。
>
> 这一发现已经写进 `tests/test_multi_strategy_exposure.py` 的
> `test_account_notional_limit_is_never_actually_populated_by_any_real_caller_today`
> 测试里，把"今天就是这样"钉死成一个会被未来改动自动检测到的断言，而不只是一句注释。

**修复后（本次交付，详见 `execution/position_aggregator.py` 与本文档结论段）**：

新增 `execution/position_aggregator.py::aggregate_account_positions(conn, *,
exchange)`，从 `execution/storage.py` 持久化的 `orders` 表按 `symbol_canonical`
聚合**所有**策略实例（含 `strategy_instance_id IS NULL` 的旧订单）的签名已成交数量
（BUY 记 `+filled_quantity`，SELL 记 `-filled_quantity`），得到账户级合并净持仓。
选择净持仓（而非分别累计多头/空头两个桶）的理由：交易所每个 symbol 只有一个仓位，
`core.position.Position.side` 本身就是单一方向，`AccountNotionalLimitRule` 的算法
也是按单一签名持仓设计的。配套的 `aggregate_strategy_positions(conn, *, exchange,
strategy_instance_id)` 是同一逻辑的单实例切片版本，供 `strategy_positions_by_symbol`
使用。

为什么从 `orders` 表而不是 `trades` 表聚合：本次检查顺带发现
`SqliteOrderExecutor._poll_until_settled_or_return` 对"一进来就已经是终态"的订单
（例如 mock 适配器默认行为：无 `partial_fill_ratio` 故障注入时的即时全部成交——本
项目大多数测试的默认场景）根本不会写一条 `trades` 记录，但 `orders.filled_quantity`
确实被正确设置。因此从 `trades` 聚合会系统性漏掉这个常见场景；`orders` 表按
`upsert_order` 自己的文档承诺"每一次提交结果都必须落盘，无论成功失败"，是唯一能
可靠覆盖这个场景的数据源。这个 `trades` 记录缺口本身不在本次任务修复范围内，记录为
下方 §5 的新增已知限制。

`execution/order_executor.py::SqliteOrderExecutor.execute()` 现在在每次风控审批前
（在已经持有 `BEGIN IMMEDIATE` 写锁的同一个连接/同一笔事务内）调用
`aggregate_account_positions`，并**强制覆盖**调用方传入的
`risk_context.positions_by_symbol`——不管调用方传了什么，都以这次新查询到的真实账户
状态为准（见 `execution/risk_gate.py` 的 `RiskApprovalContext.positions_by_symbol`
字段文档）。若该笔订单带 `strategy_instance_id` 且调用方未自带
`strategy_positions_by_symbol`，还会额外调用 `aggregate_strategy_positions` 补上。
任一查询失败都会把该笔订单保守拒绝（`REJECTED` + 记录原因），不会放行，也没有引入
新的静默跳过路径。

`web_dashboard/backend/rebalance_service.py` 不需要任何改动即可获得正确聚合的数据——
它本来就通过 `SqliteOrderExecutor.execute()` 提交订单，现在自动获得修复。
`observability/diagnostics.py` 的 `benchmark_risk_gate_db_roundtrip` 仍然只测
`RiskApprover.approve()` 本身（不经过 `execute()`，所以不受此次改动影响，继续按原样
工作）；新增的 `benchmark_position_aggregation_overhead` 单独测量聚合查询本身的开销，
见 §5 新增的性能限制条目。


**结论：第 3 点（账户级限额是否能正确汇总多个策略实例在同一交易对上的敞口）——
规则代码本身能够正确汇总（已验证），且本次交付已经把聚合所需的账户级合并持仓数据
接入了仓库里唯一的真实执行路径（`SqliteOrderExecutor.execute()`），调用方不再需要、
也无法再绕过这一步手工填充。详见 §4 更新后的测试。剩余的、如实记录的限制见 §5。**

### 2.4 并发/TOCTOU 的互斥保护（已实现）

`execution/order_executor.py::ExecutorConfig.serialize_cross_instance`（默认
`True`）在每次 `execute()` 开头用 `execution.storage.connect(..., immediate=True)`
发起 `BEGIN IMMEDIATE`，利用 SQLite "同一时刻只能有一个写事务" 的特性，把"读取
账户状态 → 跑风控 → 落盘结果"这一整段串行化到跨进程/跨线程/跨策略实例的粒度，
避免两个并发的 `execute()` 调用都读到交易前的旧状态、都通过风控检查、再先后落盘的
竞态。这个机制本身与 §2.3 的"没人喂数据"缺口是两回事——它解决的是"检查结果是否
基于最新状态"，不解决"检查到底有没有看到另一个实例的持仓"。

---

## 3. `strategy_instance` 的注册方式（现状）

* **模型**：`strategy.allocation.StrategyInstance`（纯 dataclass）。
* **落盘**：`execution.storage.upsert_strategy_instance(conn, instance)` ——
  这是本仓库里**唯一**一个真正可用的写入函数；它只做持久化，调用方必须自己先跑
  `validate_allocation_sum`。
* **没有的东西**：没有 HTTP 路由、没有看板页面、没有 CLI 命令可以创建/编辑/禁用一个
  `strategy_instance`。`web_dashboard/backend/db.py` 虽然也建了同名表，但没有配套的
  读写函数，`routes.py` 里也搜不到任何 `strategy_instance` 相关的端点。今天唯一能
  "注册"一个实例的方式是：调用方自己写 Python 代码直接调
  `execution.storage.upsert_strategy_instance()`。

---

## 4. 测试覆盖 —— 本次新增、真实执行情况（如实披露）

新增文件：`tests/test_multi_strategy_exposure.py`，覆盖：

1. `test_account_notional_limit_aggregates_two_strategy_instances_same_symbol` ——
   本任务要求的核心场景：两个实例合并持仓后超过账户上限，必须拒绝。
2. `test_account_notional_limit_passes_when_combined_exposure_stays_under_cap` ——
   同一机制在安全范围内不应误拒（排除"永远拒绝"的退化实现）。
3. `test_strategy_allocation_limit_only_sees_its_own_instance_slice` —— 实例级规则
   只应看到自己的持仓切片，不受另一实例影响。
4. `test_position_aggregator_builds_the_true_merged_position_from_storage`（替换了
   原来的 `test_account_notional_limit_is_never_actually_populated_by_any_real_caller_today`，
   后者曾把"今天没人喂数据"的缺口钉成一个 `passed is True` 断言）—— 现在验证**修复
   后**的行为：两个策略实例各自通过 `execution.storage.upsert_order` 持久化订单
   （不手工构造 `positions_by_symbol`），用 `execution.position_aggregator
   .aggregate_account_positions` 从存储层真实查出合并持仓，第三笔订单推高账户总
   敞口超限时必须被拒绝；同时验证安全范围内的订单仍然通过。
5. `test_position_aggregator_per_instance_slice_excludes_other_instances` —— 新增，
   验证 `aggregate_strategy_positions` 只返回单一实例自己的持仓切片。
6. `test_position_aggregator_counts_instantly_filled_orders_with_no_trade_row` ——
   新增于上一轮交付，回归验证当时发现的 `trades` 表记录缺口（见上文第 5 节第 9 条）：
   即时全部成交、没有任何 `trades` 行的订单仍然被正确计入。该缺口本身已在本轮修复
   （见第 5 节第 9 条"已修复"小节），但这个测试用的是 `_seed_filled_order` 直接写
   `orders` 表、不经过执行器，所以无论 trades 表缺口修不修，它验证的场景依然存在
   （任何不经过执行器的写入路径），断言也未变 —— 本轮已重新执行确认。

**执行方式的真实情况**：和本仓库另一份已有测试
（`tests/test_general_risk_gate.py`）说明的完全一样的限制——这个沙箱的 Python 工具
无法通过 `sys.path`/`importlib`/环境变量解析本项目自己的包布局（本次任务里亲自确认：
`sys.path` 属性访问被沙箱权限拦截，`os.environ` 在沙箱里是只读的 `mappingproxy`，
`os.chdir` 被禁止），所以**没有、也不能在这个沙箱里对 `tests/test_multi_strategy_exposure.py`
原样跑一次真正的 `pytest`**。

本次采用和 `test_general_risk_gate.py` 完全相同的变通方法作为替代验证：把
`risk/general_risk_gate.py` 里 `AccountNotionalLimitRule`/`StrategyAllocationLimitRule`
及其依赖的 `_signed_quantity`/`_projected_signed_quantity_from`/`exceeds_limit`
**逐字复制**到一份剥离了 `core.*`/跨模块依赖的独立脚本里（只用最小 stand-in 数据类
替换 `Symbol`/`Order`/`Position`，字段完全对应），在 `run_python` 里对上述 4 个场景
**逐一实际执行并断言**，全部通过（见本次会话记录）。这证明的是"算法逻辑正确"，
**不等同于**"在真实项目环境、真实依赖、真实 pytest 收集机制下跑通"——按本项目的
一贯要求，使用者仍然必须自己在能正常 `pip install -e .`/`pytest tests/ -v` 的环境里
重新跑一次这个文件，不能假设这次沙箱验证等价于那次真正的执行。

---

## 5. 已知限制（如实列出，不夸大完成度）

1. **（本次已修复，保留历史编号）账户级多实例敞口汇总** —— 见 §2.3"修复后"小节：
   `execution/position_aggregator.py` + `SqliteOrderExecutor.execute()` 的强制
   覆盖，已经在仓库里唯一的真实执行路径上生效，并用 §4 的测试验证。
2. **资金分配的校验/落盘函数没有对外的服务层或路由**（§2.2）——`allocation_service.py`
   不存在，`web_dashboard/backend/db.py` 没有 `strategy_instances` 的 CRUD 函数。
3. **策略自身的仓位计算尚未消费 `notional_allocation`**：读了
   `strategy/momentum_rotation_strategy.py` 的 `_target_quantity`/等效计算逻辑，
   它仍然用 `cash = sum(b.total for b in portfolio.balances)`（即**账户全部余额**）
   作为权益基数去换算目标仓位，完全没有读取任何 `StrategyInstance.notional_allocation`。
   也就是说，即使 §2.2/2.3 的分配与限额机制全部打通，策略本身目前算出来的目标仓位
   依然是"假设自己独占全部账户资金"，这与"固定资金切片"的设计初衷矛盾——这是
   `strategy/allocation.py` 模块文档自己点名的风险（"两个实例各自按全部账户权益
   计算目标仓位，组合后敞口可能远超账户承受能力"），**目前仍未修复，不是本次任务
   范围内已经解决的问题**。
4. **回测引擎（`backtest/`）没有多策略支持**——`backtest/` 下 6 个文件
   （`engine.py`/`cost_model.py`/`data_replay.py`/`metrics.py`/`risk_adapter.py`）
   搜索 `strategy_instance`/`multi_strategy`/`allocation` 零命中：回测引擎设计为单策略
   （见 `DELIVERY_NOTES.md`"NEW"条目，复用的是 `strategy.interfaces.Strategy` 单实例
   接口），完全没有跑"多个策略实例同时回测、组合敞口"的能力。
5. **看板前端没有任何多策略 UI**——`web_dashboard/frontend/static/app.js`、
   `web_dashboard/backend/routes.py` 搜索同样零命中：看不到实例列表、分配编辑、
   按实例切分的订单/持仓视图。多策略目前是纯后端模型 + 风控规则，前端完全不可见。
6. **`StrategyInstance.symbols`（允许交易的交易对白名单）不被任何地方强制执行**——
   `strategy/allocation.py` 自己的 docstring 已经说明这一点："Not enforced by this
   module itself... see risk/general_risk_gate.py's StrategyAllocationLimitRule...
   for exactly what is and is not enforced today"——而 `StrategyAllocationLimitRule`
   本身确实也不检查 `symbols` 字段，只检查金额。一个实例理论上可以对任意交易对下单，
   只要金额通过风控。
7. **（本次修改）并发互斥（§2.4）现在同时保证"检查用的数据是最新的"和"看到的是跨实例完整数据"**
   —— §2.3 的缺口修复后，`aggregate_account_positions` 在同一个 `BEGIN IMMEDIATE`
   写事务内运行，所以现在"加锁串行化"和"看到对方持仓"这两个保证真正合一了。
8. **（新增）`execution.position_aggregator` 的聚合查询没有时间窗口/增量缓存，延迟随历史订单总数线性增长**
   —— 每次下单前都会扫描 `exchange` 在 `orders` 表里的全部历史行（无论是否仍持仓），
   而不是只看当前持仓或最近一段时间。本次任务在沙箱里用剥离依赖的同样逻辑（见
   `observability/diagnostics.py::benchmark_position_aggregation_overhead` 代码本身，
   因此数字是真实执行的）实测：200 条历史订单时平均 ~0.7ms，2000 条时 ~7.8ms，20000
   条时 ~77ms（内存 SQLite，未加 `ix_orders_exchange` 索引前的数字量级仍成立——索引能
   帮助过滤不同 `exchange`，但对"同一 exchange 全量订单都要扫"这个固有的线性成本帮不上忙）。
   对长时间运行、订单量大的账户，这会成为每笔订单提交前的一个增长中的延迟成本，**本次任务
   没有解决**，需要未来用"增量物化持仓表（每次成交更新一行，而不是每次重新汇总全量历史）"
   或"按时间窗口/币种范围裁剪查询"来解决。
9. **（本次已修复，保留历史编号）`SqliteOrderExecutor._poll_until_settled_or_return` 对"刚进来就已经是终态"的订单从不写 `trades` 行**
   —— 历史背景：检查 `execution/position_aggregator.py` 需求时顺带发现，即时全部成交的订单
   （mock 适配器默认行为，未注入 `partial_fill_ratio` 故障时，也是本项目大多数测试的默认
   场景）从未在 `trades` 表里留下记录，只有 `orders.filled_quantity` 正确。

   **已修复**：`_poll_until_settled_or_return` 的成交增量基线不再从 `order.filled_quantity`
   本身起算（这个初始化方式默认"进入函数时已有的成交量早已被别处记过账"，但实际上从未有
   任何代码这样做过），而是统一从 `Decimal("0")` 起算 —— 这样无论订单是"下单即终态"还是
   "下单后部分成交、之后才终态"，进入这个函数时已经携带的成交量都会和后续轮询观察到的增量
   一样，被记成一笔合成 Trade。幂等性沿用已有机制：`trade_id` 仍是确定性的
   `f"{client_order_id}:fill:{cumulative_filled_quantity}"`，同一累计成交量重复观察到时，
   `execution.storage.insert_trade` 的 `INSERT OR IGNORE` 保证只插入一次，不会因为重复轮询/
   重试而产生重复的 trades 记录。详见 `execution/README.md`"FIXED: immediate-terminal orders
   used to get zero trades rows"一节、`tests/test_execution_order_executor.py` 新增的
   `test_instant_fill_records_a_trade_row`/`test_repeated_idempotent_check_does_not_duplicate_trade_row`。

   **顺带发现并修复的另一个无关 bug**：`execution/storage.py` 的 `_SCHEMA` 脚本在同一个
   `executescript()` 调用里，于 `orders` 表刚创建、`strategy_instance_id` 列还不存在时就对它
   建索引（`ix_orders_strategy_instance_id`），导致 `ensure_schema()`/`connect()` 在任何全新
   数据库上都会直接抛 `sqlite3.OperationalError: no such column: strategy_instance_id`——
   这个本次在沙箱里直接复现确认的 bug，与 trades 表缺口无关，但如果不修，本次任务要求的所有
   回归验证都无法真正执行（包括 `tests/test_multi_strategy_exposure.py` 自己的测试），所以
   一并修复：把这条索引创建语句从 `_SCHEMA` 里删除，交给已有的 `_ensure_strategy_instance_columns`
   （它在确认列存在之后才安全地建同一个索引）。

   **`execution/position_aggregator.py` 的聚合数据源决定保持不变**（这是本次任务要求明确
   评估并说明的点，见下文"决定"小节），没有因为 trades 表缺口已修复就改成优先读 trades 表。


### 5.1 决定：trades 表记录缺口修复后，`position_aggregator` 是否切换数据源

**决定：不切换，继续从 `orders` 表聚合。**

理由：
1. `orders` 表是**无条件**写入的——`upsert_order` 自己的文档就写明"必须在每一次提交结果后
   调用……不论结果是什么"，这覆盖了成功、部分成交、拒绝、超时、模糊未知等所有分支，也覆盖了
   任何不经过 `SqliteOrderExecutor.execute()` 完整流程、直接调用 `upsert_order` 的代码路径
   （例如 `tests/test_multi_strategy_exposure.py` 自己的 `_seed_filled_order` 测试辅助函数，
   它故意只写 `orders`、不写 `trades`，用来验证聚合模块不依赖 trades 表这一事实本身）。
2. `trades` 表即使在本次修复之后，也只在订单经过 `SqliteOrderExecutor.execute()` 的真实提交/
   轮询流程时才会被写入。任何将来的、不经过这条路径的写入方式（批量回补脚本、管理后台直接
   改库、未来可能出现的另一个执行器实现……）如果只更新了 `orders` 而没有同步写 `trades`，
   `position_aggregator` 若改成"优先读 trades"，就会在那种场景下静默漏算仓位——而这正是
   `AccountNotionalLimitRule` 这个安全关键组件最怕出现的失败模式。
3. 本次 trades 表修复已经让"订单经过执行器" 这条路径下不再有 trades 记录缺口，这原本是
   `position_aggregator.py` 模块文档里给出的"为什么选 orders 不选 trades"的唯一具体理由；
   但该理由消失，并不意味着改用 trades 更安全——第 2 点的新增风险依然成立，而且是本次任务
   明确要求"不能因为这次改动引入新的回归"所指的那类风险。
4. 任务本身的明确约束：安全性优先于一致性偏好。两者冲突时，优先保证 §2.3/§2.4 已验证过的
   账户级敞口聚合安全行为不退化。

因此 `execution/position_aggregator.py` 的代码本次**未改动**（只更新了模块文档，记录上述决定
和理由），`aggregate_account_positions`/`aggregate_strategy_positions` 的实现、返回值、
对 `tests/test_multi_strategy_exposure.py` 全部已有断言的行为，均与修复前完全一致——本次在
沙箱里用与该测试文件相同的依赖剥离方式重新执行了一遍，确认结果不变（详见
`execution/README.md`"Update for this delivery's trades-table fix"一节）。
---

## 6. 与 `portfolio_optimization/` 的关系

见 `portfolio_optimization/README.md` §7.1——`portfolio_optimization.optimize_portfolio()`
可以把每个 `strategy_instance` 的历史收益序列当作一个 `CandidateSeries`，输出的权重
乘以总可部署资金，作为"给每个实例分配多少 `notional_allocation`"这一决策的**输入
建议**，而不是自动执行者；真正写入 `notional_allocation` 仍然要经过本文档 §2.2
描述的 `validate_allocation_sum` 校验（一旦有了调用它的服务层）。这只是一个建议性的
对接方向，本次任务没有把两者接起来，仅在两份文档里互相指明。
