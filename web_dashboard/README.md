# Web Dashboard — crypto_quant_framework

轻量级可视化 + 半自动调仓 + 策略参数调整看板，替代此前考虑的 TalyxTerminal
第三方终端集成方案。本页是这个子系统的交付文档：功能范围、产品边界、启动方式、
审计日志表结构、以及必须人工复核的已知限制。**使用前请完整阅读本文档**，尤其是
"产品边界（不可妥协）"和"已知限制"两节。

---

## 0. 重要的前置事实（请先读这个）

委托任务的描述假设项目里"已有 FastAPI 骨架"。**实际检查后发现并非如此**：
在本次开发之前，这个仓库里没有任何 `main.py`/`app.py`、没有 `fastapi`/
`uvicorn` 依赖、也没有任何 HTTP 服务代码——`core/`、`exchange_interface/`、
`storage/` 都是可直接复用的库代码，但从未被一个 Web 服务包装过。同时，
`risk/interfaces.py` 和 `strategy/interfaces.py` 在本次之前是**纯抽象占位符**：
每个方法体都只有 `raise NotImplementedError`，没有任何真实的风控阈值判断或
策略计算逻辑。

本次交付因此做了三件在委托描述之外、但看板功能上线必需的事，均已尽量克制、
加了清晰文档：

1. **新建了 FastAPI 应用**（`web_dashboard/backend/main.py` 及同目录其余文件），
   而不是"在已有骨架上新增"。
2. **新增了第一个具体风控实现** `risk/dashboard_risk_gate.py`
   （kill switch、日内亏损限额、单笔/总额名义金额上限、订单数量上限）——
   仅用于看板自身的写路径，**不是**、也未接入任何自动交易循环的通用风控引擎。
3. **新增了第一个具体策略实现** `strategy/target_weight_strategy.py`
   （按目标权重计算目标仓位的参考实现），并给
   `strategy.interfaces.Strategy` 追加了 `get_param_schema`/`get_params`/
   `set_params` 三个抽象方法（原接口完全没有"参数"概念）。

这些改动全部是**增量式**的：`core/*.py` 的任何字段/类都未被修改或重新定义；
`storage/sqlite_models.py` 只追加了一张新表；原有的占位类/方法签名未被破坏。

---

## 1. 功能范围

### 只读可视化
- `GET /api/dashboard/performance` — 净值曲线（基于 `account_snapshots` 表历史）
- `GET /api/dashboard/positions` — 当前持仓 + 余额 + 持仓 vs 策略目标仓位对比
- `GET /api/dashboard/orders` — 最近订单
- `GET /api/dashboard/trades` — 最近成交
- `GET /api/dashboard/risk_status` — 风控状态（是否停止开仓、日内盈亏、拒单次数/原因）
- `GET /api/dashboard/strategy_params` — 当前策略参数（来自策略的 `get_param_schema()`，非硬编码）
- `GET /api/dashboard/audit_log` — 操作审计日志

### 半自动调仓（预览 → 确认两步，见第 3 节的安全机制）
- `POST /api/dashboard/rebalance/preview` — 计算当前持仓与策略目标仓位的差异，
  生成将要提交的具体订单列表（交易所/交易对/方向/数量/预估金额）+ 风控预检结果 + 一次性 token
- `POST /api/dashboard/rebalance/confirm` — 携带 token 二次确认后，重新跑一遍风控
  （绝不信任 preview 时的缓存结果），通过后才真正提交订单

### 调策略参数（仅参数值，见产品边界）
- `POST /api/dashboard/params/preview` — 对提交的新参数值做 schema 校验（类型 + 范围）
- `POST /api/dashboard/params/confirm` — 二次确认后写入 SQLite `config` 表并记录审计日志

### 策略实例资金分配（新增，preview → confirm 两步，同一套安全机制）
- `GET /api/dashboard/allocations` — 列出所有已注册的策略实例及其当前名义资金分配、
  占账户可用资金上限的百分比（`pct_of_account_cap`，上限不可用时为 `null`）
- `POST /api/dashboard/allocations/preview` — 新增一个实例的分配，或调整已有实例的分配；
  复用 `strategy/allocation.py` 的 `validate_allocation_sum` 校验"把这个实例的分配改成 X
  之后，所有实例分配总和是否超过账户可用资金上限"，超限时返回明确拒绝原因
- `POST /api/dashboard/allocations/confirm` — 携带 token 二次确认后，重新跑一遍校验
  （绝不信任 preview 时的缓存结果），通过后才真正调用
  `execution.storage.upsert_strategy_instance` 落盘

这是本次交付把已经写好但完全没有服务层/路由/UI 入口的 `strategy/allocation.py` +
`execution/storage.py` 的 `strategy_instances` CRUD 接起来的部分——这两块逻辑本身在
此前就已经正确实现并可独立验证（见 `strategy/MULTI_STRATEGY_DESIGN.md` §2.2），但
没有任何调用方；`web_dashboard/backend/allocation_service.py` 就是那个调用方。详见本文件
第 11 节的产品边界说明。

### 前端
`web_dashboard/frontend/index.html` + `static/app.js`：纯 HTML + htmx（仅用于按
钮/只读刷新场景，当前主要交互使用原生 `fetch`）+ 原生 JS，**无构建步骤**，
无框架依赖。两个弹窗（调仓确认 / 参数确认）展示的是后端 preview 接口返回的
具体订单/变更，不是用户随意输入的内容。

---

## 2. 产品边界（不可妥协，刻意设计不是遗漏）

- **不支持手动输入仓位数字**。前端没有任何输入框可以让用户直接填写
  "买入 X 数量"然后下单；唯一能触发下单的路径是点击"按策略调仓"，其订单
  完全来自 `risk.dashboard_risk_gate.diff_positions_to_orders()` 根据策略目标
  与当前持仓算出的差值，用户无法修改这个计算结果。
- **不支持编辑策略代码**。没有代码编辑器、没有文件上传入口、后端任何地方都
  没有 `exec`/`eval`、没有向 `strategy/` 目录写文件的代码路径。调参数时，
  参数名必须已经出现在策略的 `get_param_schema()` 里，否则直接拒绝
  （`ParamValidationError` → HTTP 400）。
- **两步预览-确认是服务端强制的，不是前端约定**。`confirm` 端点在服务端用
  HMAC 签名 token 校验：token 必须是本次 action 对应的、payload 哈希完全匹配
  （confirm 时重新计算一遍要确认的内容，和 token 里绑定的哈希比较）、未过期、
  且未被使用过（`web_dashboard_consumed_tokens` 表的主键唯一约束保证单次使用）。
  任何一项不满足都会被拒绝并写入审计日志，不会静默失败也不会继续执行。
- **写操作必须先过风控检查**。`rebalance/confirm` 和 `params/confirm` 都会调用
  `risk.dashboard_risk_gate.DashboardRiskGate`，拒绝时返回具体原因（中文可读文案），
  绝不静默失败。

---

## 3. 两步预览-确认的 token 机制（安全核心）

`web_dashboard/backend/security.py` 实现：
1. `preview` 计算出具体内容（订单列表 / 参数变更）后，对 `action + 内容` 做
   SHA-256 哈希，与一个 16 字节随机 nonce、过期时间（默认 120 秒，
   `DASHBOARD_PREVIEW_TOKEN_TTL_SECONDS` 可调）一起，用服务端密钥
   （`DASHBOARD_TOKEN_SECRET`，未设置时每次进程启动随机生成）做 HMAC-SHA256 签名，
   拼成 token 返回给前端。
2. `confirm` 收到 token 后：
   - 用**当前实时状态**重新计算一遍"应该确认的内容"（调仓是重新 diff 当前持仓
     与目标仓位；参数修改是重新校验前端传回的 new_values）；
   - 验证 token 签名、action、过期时间、以及这个"重新计算的内容"的哈希是否与
     token 里绑定的哈希一致——**不一致就拒绝**，这正是"防止绕过预览步骤直接
     提交不同内容"的机制；
   - 验证这个 token 的 nonce 之前没被消费过（`INSERT` 到
     `web_dashboard_consumed_tokens`，主键冲突即拒绝）；
   - 通过以上全部检查后，才重新跑一次风控（见下一节），风控通过才真正提交。

---

## 4. 审计日志表结构

新表 `web_dashboard_audit_log`（见 `storage/sqlite_models.py` 的
`WebDashboardAuditLogRecord` 以及对应的 Alembic 迁移
`storage/alembic/versions/0002_web_dashboard_audit_log.py`）：

| 列 | 类型 | 说明 |
|---|---|---|
| `id` | INTEGER PK | 自增主键 |
| `timestamp_ms` | BIGINT | 本条记录写入时间（epoch 毫秒） |
| `request_id` | TEXT | 同一次调仓/调参操作的多个步骤共享同一个 `request_id`（即 preview 返回的 `request_id`） |
| `actor` | TEXT | 操作人标识（取自认证身份 `DASHBOARD_ACTOR`，不信任请求体；见下方"已知限制"） |
| `action_type` | TEXT | `rebalance_preview` / `rebalance_confirm` / `params_preview` / `params_confirm` 之一 |
| `step` | TEXT | `request` / `risk_check` / `execution` 之一——对应"请求发起、风控审批结果、订单提交结果"三步 |
| `request_json` | JSON | 该步骤的请求内容（如待下单列表、待修改参数） |
| `risk_result_json` | JSON\|NULL | 该步骤的风控结果（`{"passed": bool, "reason": str\|null}`），仅 `risk_check` 步骤会填 |
| `execution_result_json` | JSON\|NULL | 该步骤的执行结果（提交的订单/应用的参数，或被拒绝的原因），仅 `execution` 步骤会填 |

审计日志是**只追加**的：看板代码里没有任何 `UPDATE`/`DELETE` 这张表的路径。
即使流程中途失败（比如风控拒绝），已经写入的步骤记录也会保留，不会被回滚或覆盖。

`web_dashboard_consumed_tokens` 表（nonce 主键 + 消费时间）是 token 单次使用
强制机制的实现，不属于审计日志，但服务于同一安全目标，一并说明于此。

---

## 5. 如何启动

### 本地（无 Docker）

```bash
cd crypto_quant_framework
pip install -e ".[dev]"   # 或 uv sync --extra dev
export DASHBOARD_API_TOKEN="$(python -c 'import secrets; print(secrets.token_urlsafe(32))')"
uvicorn web_dashboard.backend.main:app --host 127.0.0.1 --port 8787
# 打开 http://127.0.0.1:8787 （页面会提示输入 API token）
```

**API 认证**：所有 `/api/dashboard/*` 接口都要求请求头
`Authorization: Bearer <DASHBOARD_API_TOKEN>`（常量时间比较）。若未设置
`DASHBOARD_API_TOKEN`，接口一律返回 503（fail closed）。审计日志里的 `actor`
取自认证身份（环境变量 `DASHBOARD_ACTOR`，默认 `api-token`），请求体中的
`actor` 字段会被忽略。默认只监听 `127.0.0.1`；不要在未加 TLS 反向代理的情况下
绑定到 `0.0.0.0`。

默认连接的 SQLite 文件是 `./data/sqlite/app.db`（与 `docker-compose.yml`
里 `app` 服务挂载的是同一个文件）。可以用环境变量 `DASHBOARD_SQLITE_PATH`
指向别的路径。

### Docker

`docker-compose.yml` 新增了一个 `dashboard` 服务（和已有的 `app` 测试服务
并列，没有合并进同一个容器定义里，便于分别启动/重启）：

```bash
docker compose up --build dashboard
# 打开 http://localhost:8787
```

默认把容器内 `8787` 端口映射到宿主机 `8787`。如需修改，编辑
`docker-compose.yml` 的 `dashboard.ports`。

Compose 只把端口发布在宿主机 `127.0.0.1:8787`（容器内 uvicorn 绑定 `0.0.0.0`
仅是为了让 Docker 端口转发可达）。需在 `.env` 中设置 `DASHBOARD_API_TOKEN`，
否则 API 一律 503。只有单个共享 bearer token、没有多用户登录——不要把这个端口
直接暴露到非本机网络，除非前面加了 TLS 反向代理。

---

## 6. 测试执行情况（如实报告，不夸大）

本次开发环境**没有** shell/子进程执行工具，无法把 `pytest` 作为外部进程调用
（这和本项目 `DELIVERY_NOTES.md` §3f 描述的历史情况一致：`pytest` 在那次开发
中也从未被真正执行过）。代码执行工具本身存在，但运行在一个隔离命名空间里，
`sys.path`/`sys.modules` 均不可写，因此 `import core`、`import web_dashboard`
等解析项目自身包结构的 import 在该沙箱里会失败（`ModuleNotFoundError`），
与是否安装了依赖无关。

实际做到的验证分三个等级，如实列出：

1. **真正执行并通过**（在沙箱里用该文件的原始源码，去掉/替换了少数仅用于类型
   注解、运行时不执行的 import 后 `exec()`，逻辑代码未做任何改写）：
   - `web_dashboard/backend/security.py` 的全部 token 签发/校验分支
     （签名篡改、action 不匹配、密钥错误、过期、格式错误、payload 哈希一致性）
     —— 对应 `tests/web_dashboard/test_security_tokens.py`。
   - `web_dashboard/backend/db.py` 的 config 读写、三步审计日志写入与查询、
     token nonce 单次使用强制、空库查询、账户快照读写
     —— 对应 `tests/web_dashboard/test_db_layer.py`。
   - `risk/dashboard_risk_gate.py` 的全部风控判定分支（kill switch、日内亏损
     限额、空调仓拒绝、单笔/总额名义金额上限、订单数量上限、参数修改门禁、
     仓位差异计算的方向与碎股过滤）——对应 `tests/test_dashboard_risk_gate.py`
     （该文件顶部注释说明了具体的沙箱变通方式）。
2. **语法级验证**：`web_dashboard/` 下所有 `.py` 文件以及新增/修改的
   `risk/`、`strategy/`、`storage/` 文件均用 `ast.parse()` 校验过，均无语法错误。
3. **仅代码审查，未执行**：`web_dashboard/backend/services.py`、
   `rebalance_service.py`、`params_service.py`、`routes.py`、`main.py`，以及
   依赖它们的 `tests/web_dashboard/test_api_rebalance_and_params.py`
   （该文件顶部注释里重复了这条声明）。这些文件导入了 `core`/
   `exchange_interface`/`strategy`/`risk` 的真实包路径，在当前沙箱里无法执行。

**在信任这次交付之前，请你自己在一个正常的开发环境里运行一次**：

```bash
pip install -e ".[dev]"
pytest tests/ -v
```

尤其关注 `tests/web_dashboard/test_api_rebalance_and_params.py`——这是唯一一个
覆盖预览-确认 token 机制、风控拒绝行为、审计日志写入这三件事在**真实
HTTP 层**（而不是被测单元直接调用）下表现是否正确的测试文件，也是本次交付
里"写了但没跑过"的部分。

---

## 7. 已知限制 / 需要人工复核的风险点

1. **只有单一共享 bearer token 认证，没有多用户登录**（部分修复）。所有 API 需要
   `Authorization: Bearer $DASHBOARD_API_TOKEN`，未配置时 fail closed（503）。
   `actor` 取自服务端配置的 `DASHBOARD_ACTOR`（默认 `api-token`），请求体中的
   `actor` 被忽略——但持有同一 token 的人在审计日志中无法区分。需要按人审计时
   仍应在前面加 SSO / mTLS 反向代理。
2. **`account_snapshots` 表目前没有任何写入方**。看板的"净值曲线"、"当前持仓"
   完全依赖这张表有数据。**此限制已修复**：`execution.reconciliation.Reconciler.
   reconcile_once()` 现在每次对账时都会把拉取到的交易所余额/持仓持久化为一条
   `account_snapshots` 记录（详见 `execution/README.md`「account_snapshots now
   has a writer」一节），该记录由同样的原生 `sqlite3` schema 写入，`web_dashboard`
   这边无需任何改动即可读到。**新的使用前提**：这两块面板（以及第 10 条的资金
   分配功能）仍然要求该交易所至少成功对账过一次——系统刚启动、或某交易所从未
   被对账过时，这两块面板依旧会显示"暂无数据"，这不再是"功能未实现"，而是
   "尚未对账"，运维需要先安排 `reconcile_once()`（手动跑一次或接入调度）。
3. **净值曲线是近似值**，用快照里记录的现金余额 + 持仓按各自"建仓价"
   （而非实时行情）估算，没有做跨计价币种的汇率换算。多计价币种的组合会被
   低估/高估，具体见 `services.py` 里 `get_performance()` 的文档字符串。
4. **参考价（下单金额估算 / 目标仓位对比用的价格）来自 `trades` 表里该交易对
   最近一次成交价**，退而求其次用持仓的 `entry_price`。如果这个交易对还从未
   有过成交记录、也没有持仓，看板会明确标注"参考价不可用"而不是瞎猜一个数字，
   但这也意味着"调仓预览"在这种情况下算不出可执行的订单。
5. **调仓确认的下单执行路径默认写死为内存 mock 交易所**
   （`exchange_interface.registry.create_adapter_pair("mock", "spot")`），**不会**
   碰真实交易所。mock 模式下 `rebalance_service` 使用一个进程内共享的 `MockExchangeState`，
   并按需为本次计划订单涉及的交易对注册合约（裸的 mock 状态不含任何合约，否则会全部报
   "unknown symbol"）；该状态随进程重启清空。要接到真实交易所，需要显式修改
   `web_dashboard/backend/config.py` 的 `EXECUTION_EXCHANGE`/`EXECUTION_MARKET`
   （或设置对应环境变量），并且——这是硬性前提——先完成根目录
   `DELIVERY_NOTES.md` 第 6 节"Go-live checklist"里该交易所的全部检查项
   （该文档明确说明三个交易所适配器都从未与真实交易所网络验证过）。
6. **`risk/dashboard_risk_gate.py` 是本仓库第一个"真正会拒绝"的风控实现，
   但范围很窄**：只覆盖本看板自己的写路径（调仓确认、调参确认），不是、也没有
   接入任何自动化策略执行循环的通用风控引擎。它的阈值（`max_order_notional`
   等）目前只能通过直接写 SQLite 的 `config` 表（key=`dashboard_risk_limits`）
   调整，看板本身没有提供修改这些阈值的 UI/API——这是刻意的，因为"调整风控
   限额"这件事本身的风险/审批要求可能比"按策略调仓"更高，本次交付选择不在
   范围内处理，留给后续迭代单独设计审批流程。
7. **`strategy/target_weight_strategy.py` 是参考实现，不是真实交易信号**。
   它只会按配置的目标权重、当前估值和最近成交价算出一个目标仓位，不看任何
   技术指标或模型；换成真正的策略只需要实现同一个 `Strategy` ABC（包括新增的
   `get_param_schema`/`get_params`/`set_params`），`web_dashboard/` 的代码不需要改。
8. **进程重启会使所有未确认的 preview token 失效**（除非设置了固定的
   `DASHBOARD_TOKEN_SECRET` 环境变量——即使设置了，重启也会清空内存里的当前
   风控/策略状态，因为它们每次请求都从 SQLite 的 `config` 表重新加载，这点
   不受重启影响；真正受影响的只是 HMAC 签名密钥如果是随机生成的，重启后旧
   token 验证会失败，提示用户重新预览即可，不是数据丢失）。
9. **单进程部署假设**：如果要水平扩展为多副本，必须设置相同的
   `DASHBOARD_TOKEN_SECRET`（否则一个副本签发的 token 无法被另一个副本验证），
   并且要清楚 `web_dashboard_consumed_tokens`/`web_dashboard_audit_log` 这些
   SQLite 表在多进程并发写入下的锁竞争行为——本次交付没有做多副本场景的验证。
10. **策略实例资金分配的「账户可用资金上限」来自 `account_snapshots` 的最新快照**
    （各资产 `free` 余额之和），和「净值曲线」「当前持仓」完全同一个数据源，因此继承第 2 条
    的（已修复的）写入机制：`reconcile_once()` 是这张表唯一的写入方。在一个全新部署里，或者
    任一交易所从未被对账过时，`GET /api/dashboard/allocations` 仍会正常返回空列表，但任何
    `allocations/preview`/`confirm` 都会被**明确拒绝**（`account_notional_cap_source`
    返回 `"unavailable_no_account_snapshot"`，`risk_result.reason` 现在明确提示"请先对该交易所
    成功运行一次对账（`Reconciler.reconcile_once()`）"），而不是误判为"没有配置上限、放行一切"，
    也不是一个让人困惑的通用拒绝——这是本次交付特意做出的选择，见下方第 11 节"产品边界"。

---

## 8. 文件清单

```
web_dashboard/
├── README.md                      本文件
├── backend/
│   ├── main.py                     FastAPI app 入口（uvicorn 目标）
│   ├── routes.py                   API 路由（HTTP 薄层）
│   ├── config.py                   路径/密钥/TTL 配置
│   ├── db.py                       SQLite 读写（stdlib sqlite3，表结构与 storage/sqlite_models.py 对齐）
│   ├── security.py                 预览-确认 token 签发/校验（HMAC，纯 stdlib）
│   ├── schemas.py                  pydantic 请求/响应模型（core 模型的 JSON 线上表达，非新数据结构）
│   ├── services.py                 只读查询 + 目标仓位 vs 实际持仓 diff
│   ├── risk_service.py             风控网关的加载/持久化（复用 config 表）
│   ├── strategy_registry.py        策略实例的加载/持久化（复用 config 表）
│   ├── rebalance_service.py        调仓 preview/confirm 业务逻辑
│   ├── params_service.py           策略参数 preview/confirm 业务逻辑
│   └── allocation_service.py       策略实例资金分配 preview/confirm 业务逻辑（本次新增）
└── frontend/
    ├── index.html                   单页面（无构建步骤）
    └── static/app.js                原生 JS：preview → 弹窗二次确认 → confirm

新增/修改的项目其他文件：
risk/dashboard_risk_gate.py          第一个具体风控实现（本次新增）
strategy/target_weight_strategy.py   第一个具体策略实现（本次新增）
strategy/interfaces.py               增量追加 StrategyParamSpec + get_param_schema/get_params/set_params
storage/sqlite_models.py             增量追加 WebDashboardAuditLogRecord
storage/alembic/versions/0002_web_dashboard_audit_log.py   对应的 Alembic 迁移
pyproject.toml                       增加 fastapi/uvicorn 依赖，web_dashboard 纳入打包/mypy 范围
Dockerfile / docker-compose.yml      新增 dashboard 服务，暴露 8787 端口
tests/test_dashboard_risk_gate.py            风控逻辑单测（已执行）
tests/web_dashboard/test_security_tokens.py  token 机制单测（已执行）
tests/web_dashboard/test_db_layer.py         SQLite 层单测（已执行）
tests/web_dashboard/test_api_rebalance_and_params.py  API 集成测试（已编写，未在本沙箱执行，见第 6 节）
tests/web_dashboard/test_allocation_token_and_audit.py  分配action的token+审计日志单测（本次新增，已执行，见第 11.4 节）
tests/test_allocation_sum_validation.py                 分配总和校验逻辑单测（本次新增，已执行，见第 11.4 节）
tests/web_dashboard/test_allocation_api.py               分配功能 API 集成测试（本次新增，已编写，未在本沙箱执行，见第 11.4 节）
```

## 9. 执行层接入更新（后续一次任务，写在本文件写完之后）

`execution/` 包之前只是抽象占位符（`raise NotImplementedError`），`rebalance_service.py`
的 `confirm_rebalance` 当时是直接手写 `Symbol` 并调用 `pair.trading.place_order(...)`，
没有本地幂等记录、没有超时安全重试、除审计日志外也没有把订单持久化到 `orders` 表。
这两点在后续一次任务里都变了：`execution/` 现在有真实的
`execution.order_executor.SqliteOrderExecutor` 实现，`confirm_rebalance` 也改为通过它
提交订单。第 7 节「已知限制」里关于"调仓确认默认写死 mock 交易所"（第 5 条）这一点本身
没有变——仍然默认 mock，仍然需要显式改配置才能接真实交易所——但订单提交路径本身的可靠性
特性（幂等、超时确认、持久化、对账后暂停开关）发生了实质变化。完整说明、新的行为、以及
这次改动"实际跑没跑过测试"的诚实披露，见 `execution/README.md`（尤其其中「web_dashboard
behavior change」与「Testing: what was actually run, honestly」两节），这里不重复展开。


## 10. 告警通知 + 手动 Kill Switch 端点（又一次后续任务）

本次任务新增了两件事：

1. **`POST /api/dashboard/kill_switch`** —— 看板上“人工点击停止/恢复交易”的第一个真实
   端点。之前这个路径不存在（第 7 节列过的旧限制：`dashboard_risk_limits` 只能直接改 SQLite，
   看板只显示不写）。现在路由通过 `risk_service.set_trading_halted` 调用
   `execution.kill_switch.set_halted`，与对账偏差/模糊订单触发的 halt 走**完全同一条代码路径**，
   没有二步预览-确认 token（停止/恢复是安全性动作，不是会增加交易风险的动作，因此没有
   与 `rebalance`/`params` 相同的延迟确认设计），但会写审计日志（`action_type="kill_switch"`）。
2. **`notifications/`（新包）** —— kill switch 翻转、对账发现偏差、订单进入模糊状态时，现在会尝试
   通过 Webhook/Telegram 推送一条告警（默认关闭，需要 `NOTIFICATIONS_ENABLED=true` 才会实际发送）。
   详见 `notifications/README.md`。这个模块与 `web_dashboard/` 没有任何反向依赖：是
   `execution/kill_switch.py`（被 `risk_service.set_trading_halted` 间接调用）和
   `execution/reconciliation.py`/`execution/order_executor.py` 在触发点主动调用它，不是 `web_dashboard`
   直接调用。

和执行层那次任务一样的诚实披露：**本次没有在这个开发沙箱里实际执行过 `pytest`**（原因与
`execution/README.md`、`notifications/README.md` 完全一致：沙箱禁止 `sys.path` 修改/`os.chdir`/
`importlib`，这个项目的包互相为平行目录从未被安装，因此跨包 `import` 在这个沙箱里无法解析）。
`tests/test_notifications.py` 按本项目现有约定写就，用 `ast.parse()` 验证语法，并通过一个独立的、在
沙箱里直接运行的内联复刻实现验证了调度器的线程/异常隔离逻辑确实按预期工作，但这**不等于**
跑过真正的测试文件。部署前请自行运行 `pytest tests/test_notifications.py -v`。

## 11. 策略实例资金分配管理（本次任务新增）

### 11.1 做了什么

新增 `web_dashboard/backend/allocation_service.py`，把此前已经正确实现、但完全没有
服务层/路由/UI 的 `strategy/allocation.py`（`StrategyInstance` / `validate_allocation_sum`）
和 `execution/storage.py`（`upsert_strategy_instance` / `get_strategy_instance_row` /
`list_strategy_instance_rows`）接到看板上，复用了与 `rebalance_service.py`/`params_service.py`
完全相同的 preview→confirm/HMAC token/三步审计日志机制（见本文件第 3、4 节），没有另起
一套安全模式。同时新增 `routes.py` 的三个端点（§1）、`schemas.py` 的请求/响应模型、以及
前端一个新区块+确认弹窗（复用现有的纯 HTML+htmx+原生 JS 风格与二次确认弹窗模式）。

### 11.2 产品边界：超额分配一律拒绝重新提交，绝不做静默裁剪

这不是本次任务新发明的规则——是 `strategy/allocation.py` 的 `validate_allocation_sum`
自己文档里已经写明的设计决策（"拒绝、不做静默裁剪"），`allocation_service.py` 只是原样
遵守，不会在服务层加一层"自动把超额部分砍掉再提交"的便利逻辑。理由与 `rebalance_service.py`
的设计说明完全一致：操作员在确认弹窗里看到并点击确认的数字，必须和最终生效的数字完全一致，
不允许二者之间出现任何静默偏差。调用方想要更小的分配，只能自己改小数字重新提交一次。

### 11.3 「账户可用资金上限」从哪里来——如实说明可靠性

`validate_allocation_sum` 需要一个 `account_notional_cap`（账户总可用资金）才能判断"总分配
是否超限"。本次检查后确认：**这个数字目前只能来自 `account_snapshots` 表的最新快照**（取
该交易所最新一行快照里每个资产 `free` 余额之和，即"当前空闲、未被挂单占用的现金"，区别于
`services.get_performance` 算的"净值"——净值还包含持仓市值，不是这里要回答的"还有多少没分配
出去的钱"这个问题）。这和看板"净值曲线""当前持仓"用的是同一张表，也继承了同一个限制
（见第 7 节第 2 条，该限制已修复）：**`execution.reconciliation.Reconciler.reconcile_once()`
现在是 `account_snapshots` 唯一的写入方**，每次对账时自动落一条快照。

这意味着在一个全新部署、或者该交易所从未被对账过之前（即从未成功运行过一次
`reconcile_once()`），`account_notional_cap` 仍然是
`None`。`risk/interfaces.py` 里 `exceeds_limit` 对 `None` 的约定是"操作员主动选择不设上限，
一律放行"——但这里的 `None` 不是操作员的选择，只是看板不知道账户真实可用资金。继续套用
"None=放行"的语义会让这个安全检查在恰恰最需要它、却又最没有数据支撑的时候无声消失。所以
`allocation_service.py` 做了一个明确的选择：**从不把 `None` 传给 `validate_allocation_sum`**，
而是在 `account_notional_cap` 不可用时，自己构造一个失败的 `risk_result`，原因写明"快照缺失，
为避免在不知道真实可用资金的情况下接受/拒绝分配，明确拒绝本次变更"。代价是：在
`account_snapshots` 有该交易所的数据之前（也就是对该交易所成功跑过至少一次
`reconcile_once()` 之前），这个看板上的资金分配管理功能实际上不可用（新增/调整都会
被拒绝）——现在的拒绝原因会明确指出"请先完成一次对账"，而不是一个让人困惑的通用拒绝；
这是诚实的限制加一条清晰的操作指引，不是把它伪装成"去配置更高上限就行"的小问题。

### 11.4 测试执行情况（如实报告）

延续本项目的披露传统（见第 6 节），三个等级：

1. **真正执行并通过**：`tests/web_dashboard/test_allocation_token_and_audit.py`
   （对 `allocation_set` 这个 action 名，`security.py`/`db.py` 的 token 签发校验、单次消费、
   payload 篡改拒绝、过期拒绝、三步审计日志写入——这两个文件本身没有任何项目内部 import，
   在本次交付的沙箱里直接读取真实源码 `exec()` 执行，不是复刻）；
   `tests/test_allocation_sum_validation.py`（`validate_allocation_sum`/`total_allocated`
   的拒绝/放行/自我排除/负数拒绝/`None`=不限 六个场景，用与 `tests/test_general_risk_gate.py`/
   `tests/test_multi_strategy_exposure.py` 完全相同的"剥离依赖逐字复刻"方法论在沙箱里执行，
   因为 `import risk`/`import strategy` 在这个沙箱里会因为 `import core` 失败而失败）。
2. **仅代码审查，未执行**：`web_dashboard/backend/allocation_service.py`、`routes.py`/
   `schemas.py` 的改动，以及依赖它们的 `tests/web_dashboard/test_allocation_api.py`
   （HTTP 层端到端测试，覆盖 preview→confirm token 机制、分配总和超限拒绝、账户快照缺失
   拒绝、审计日志）。原因与第 6 节列出的其他 API 测试文件完全一样：这些文件会经由
   `execution.storage`/`web_dashboard.backend.services` 传递 import `core.*`，这个沙箱
   无法解析（`sys.path` 本身在这个沙箱里被禁止修改，比第 6 节记录的限制还更严格一层），
   `pytest` 本身也无法 `import`（触发了被禁止的 `import code`）。
3. **在信任这次交付之前，请你自己在一个正常的开发环境里跑一次**：
   ```bash
   pip install -e ".[dev]"
   pytest tests/web_dashboard/test_allocation_api.py tests/test_allocation_sum_validation.py tests/web_dashboard/test_allocation_token_and_audit.py -v
   ```

### 11.5 没有破坏什么

`allocation_service.py`、`routes.py`、`schemas.py`、前端文件的改动都是纯增量：
- 没有修改 `rebalance_service.py`/`params_service.py`/`services.py` 的任何既有函数；
- 没有修改 `web_dashboard/backend/db.py` 的任何既有函数或表结构（`strategy_instances`
  表的 `CREATE TABLE IF NOT EXISTS` 定义本来就已经存在，这次复用，没有改列）；
- 落盘复用的是 `execution/storage.py` 已经写好的 `upsert_strategy_instance`，没有在
  `web_dashboard/backend/db.py` 里再实现一套平行的 CRUD（`strategy/MULTI_STRATEGY_DESIGN.md`
  §2.2 特意提醒过这个落盘函数已经存在、不要重新发明）；
- `index.html`/`app.js` 只新增了一个区块 + 一个弹窗 + 对应的 JS 事件绑定，没有改动
  任何既有区块/弹窗/函数的行为，`refreshAll()` 的既有调用列表只是多了一项
  `loadAllocations()`。

### 11.6 `account_snapshots` 写入方修复（又一次后续任务，测试执行情况如实报告）

第 7 节第 2 条、第 11.3 节原先记录的限制——`account_snapshots` 表没有任何写入方，
导致 `account_notional_cap` 永远是 `None`、资金分配功能实际上完全不可用——已修复：
`execution.reconciliation.Reconciler.reconcile_once()` 现在每次对账都会把拉取到的
交易所余额/持仓映射并落一条 `account_snapshots` 记录，完整设计说明见
`execution/README.md`「account_snapshots now has a writer」一节。本模块
（`allocation_service.py`）的读取逻辑、以及"快照缺失时明确拒绝而不是放行"的设计，
代码本身没有改动——改的是上游现在真的会写数据了，以及快照缺失时的拒绝原因文案
（现在会明确提示"请先成功运行一次对账 `reconcile_once()`"，而不是泛泛的拒绝)。

**测试执行情况**：延续第 11.4 节的披露传统——
`tests/test_execution_order_executor.py::TestReconciliation` 新增的三个用例
（`test_reconcile_once_writes_account_snapshot_with_correct_field_mapping`、
`test_repeated_reconciles_append_history_and_latest_is_most_recent`、
`test_snapshot_write_failure_does_not_mask_discrepancy_or_kill_switch`）用与
`tests/test_allocation_sum_validation.py` 相同的"剥离依赖逐字复刻"方法论，在本次
交付的沙箱里对**真实的、未经改写的** `Reconciler.reconcile_once()` 源码（仅剥离了
无法解析的跨包 import 行）直接 `exec()` 执行，确认了：快照字段映射正确、连续多次
对账是追加历史而非覆盖、以及快照写入失败不会掩盖已经检测到的偏差或阻止 kill switch
翻转。`tests/web_dashboard/test_allocation_api.py` 新增的端到端用例
（`test_reconcile_once_is_a_real_substitute_for_seeding_the_snapshot_by_hand`）未在
本沙箱执行，原因与第 11.4 节列出的其他 HTTP 层测试完全一样（`sys.path` 被禁止修改，
`pytest` 本身也无法 `import`）——请在正常开发环境里额外跑一次
`pytest tests/test_execution_order_executor.py tests/web_dashboard/test_allocation_api.py -v`
确认。

## 12. 全自动交易控制面板（auto_trader）

新增 `web_dashboard/backend/auto_trader_service.py` 与以下端点（同样需要 Bearer token，并写审计日志）：

- `GET  /api/dashboard/auto_trader/status` —— 模式、kill switch、runner 心跳与上个周期、待审批计划、一键平仓状态、模拟盘权益/盈亏、最近周期；
- `POST /api/dashboard/auto_trader/mode` `{"mode": "AUTO|APPROVAL|PAUSED", "reason"}`；
- `POST /api/dashboard/auto_trader/plan/preview` `{"plan_id"}` → 一次性 token；`POST .../plan/approve` `{"plan_id","token"}`；`POST .../plan/reject` `{"plan_id","reason"}`；
- `POST /api/dashboard/auto_trader/flatten/preview` → token；`POST .../flatten/confirm` `{"request_id","token"}`（同时把模式切到 PAUSED）。

看板本身不替 runner 下单，只修改共享 SQLite 状态，由 `execution/auto_trader.py` 轮询执行。前端顶部新增「全自动交易」面板，并可切换看板显示的交易所（模拟盘填 `paper`）。运行方式见根目录 README「全自动交易与模拟盘」。配置：`AUTO_EXCHANGE` / `AUTO_MARKET` / `AUTO_DEFAULT_MODE`（需与 runner 一致），`STRATEGY_EXCHANGE` / `STRATEGY_MARKET_TYPE`（默认权重的交易所/市场前缀）。
