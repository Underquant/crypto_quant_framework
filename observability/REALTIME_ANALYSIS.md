# REALTIME_ANALYSIS.md — 全链路延迟诊断报告

> **后续更新**：第 1-6 节是本文件最初成文时的内容，当时的交付范围只做测量/诊断、不做修复（见下面这段任务性质声明）。第 7 节「修复后对比」是后续一次交付新增的内容，针对下面明确列出的四个"结构性改动"候补任务中的三个（Parquet 异步落盘、WAL 开启、WS 参数调整——风控内存化仍未落地）做了实际代码修改并验证，请直接跳到本文件末尾的「7. 修复后对比」一节查看。第 1-6 节的诊断结论本身没有被推翻，予以保留。

**任务性质声明（请先读这段）**：本次任务的交付目标是“测量和诊断”，不是“修复”。下文中凡是发现的问题，均只给出修复建议，不在本次改动中实现——结构性改动（重写 `parquet_store.py` 的写入方式、风控内存化、WAL 开启、WS 参数调整）都明确留给后续四个独立任务。本次唯一落地的代码改动是：(1) 新增 `observability/` 延迟打点基础设施，(2) 在 `mock_adapter`、`parquet_store.write_rows`、`order_executor.execute` 三处关键路径插入打点调用，(3) 新增本报告与其单元测试。没有改动任何业务逻辑分支、没有重写任何现有函数的执行顺序。

**如实披露：本报告中哪些数字是"实测"，哪些是"代码审查推算"**

本报告的测量代码运行在两个不同的环境里，这里必须说清楚区别：

1. **本次交付撰写时使用的 agent 测量沙箱**：一个被严格限制的 Python 执行环境，`sys.path` 的读写被完全禁止、`importlib`/`pytest`/`gc` 模块的 import 被禁止、`os.fsync` 被禁止。这意味着：
   - **无法**在这个沙箱里 `import pyarrow`（import 链上会触发对 `gc` 模块的 import，被沙箱拦截），所以**无法**直接调用 `pq.write_table` 本身来测量它的真实耗时。
   - **无法**用 `sys.path.insert(...)` 把仓库代码当作 `core.xxx` / `execution.xxx` 包导入，所以**无法**原样 `import` 并调用 `execution/risk_gate.py` 里的真实函数对象。
   - **无法**调用 `pytest` 本身（`pytest` 内部 import 了被禁的 `code` 模块）。
2. **真实部署环境**（开发者本机 / CI / Docker 镜像，`pyproject.toml` 声明的依赖齐全）：这里 `pyarrow`、`pytest` 都能正常运行，下文给出的"本次沙箱无法做到，需要您在真实环境复验"的每一项都列在了"验证状态"列里，照此复验即可。

为了在条件受限的沙箱里仍然拿到**真实的、可信的**数字而不是空想的估算，采用了下面的折衷方案，并在每个数字旁边标注清楚：

| 数字 | 方法 | 标注 |
|---|---|---|
| SQLite 两次 `SELECT` 往返耗时 (`risk_gate` 诊断) | **逐字复制** `execution/storage.py` 的 `connect`/`ensure_schema`/`get_config` 与 `risk/dashboard_risk_gate.py`/`execution/risk_gate.py` 的审批逻辑源码，在沙箱里内联执行（因为沙箱封锁了把仓库当包 `import` 的能力），对一个**真实的、文件落盘的**（非 `:memory:`）SQLite 库跑了 500 次 | **实测**（真实 SQLite 文件 I/O，真实 SQL 语句，只是没有经过 `import` 这一步） |
| 事件循环阻塞时长 (heartbeat 延迟) | 用等价的"同步阻塞磁盘写"（`json.dump` + `flush`，因为 `pyarrow` 在此沙箱不可用）代替 `pq.write_table` 做了同样结构的基准（直接内联调用，不经过 `run_in_executor`），测量并发的心跳协程被实际延迟了多久 | **实测（代理实现）**——阻塞"有没有发生"是对 `parquet_store.py` 源码的直接事实判断（下面会展示该文件里那一行调用没有 `await`/`run_in_executor`），阻塞"持续多久"用的是代理基准，量级供参考，不代表 `pq.write_table` 本身的确切毫秒数 |
| WAL 模式是否开启 | 对仓库里每一处 `sqlite3.connect(...)` / `PRAGMA` 的全文检索 | **代码审查推算**（100% 确定性结论——这是"有没有这行代码"的事实判断，不需要跑起来验证） |
| 风控审批是否有 DB 往返 | 对 `execution/risk_gate.py` → `risk/dashboard_risk_gate.py` → `execution/storage.py` 的调用链逐行跟踪 | **代码审查推算**，并由上面那条"实测"数字印证 |
| 三交易所 WS 心跳/重连参数 | 对 `adapters/*/ws_client.py` 源码里的常量和构造函数默认值全文检索 | **代码审查推算**（读的是硬编码常量，不是运行时行为，无需实测） |
| 单元测试是否真的跑过 | 见本文"测试"一节 | 如实说明：`pytest` 本身没有被调用；16 个测试函数体被原样执行且全部通过 |

---

## 1. 延迟打点基础设施 — 设计与理由

新增 `observability/latency.py`，核心是三个东西：

* `Stage`：8 个命名检查点的枚举（`EXCHANGE_TS` / `RECEIVED_TS` / `NORMALIZED_TS` / `STORED_TS` / `STRATEGY_TS` / `RISK_APPROVED_TS` / `ORDER_SUBMITTED_TS` / `EXCHANGE_CONFIRMED_TS`），与 `STAGE_ORDER` 定义的管道顺序。
* `LatencyTracker` / `LatencyRecord`：一个按**关联 id**（correlation id）分组的内存字典，每个 id 下记录它经过的各个 `Stage` 的时间戳（epoch ms）。提供 `hop_ms(a, b)`、`consecutive_hops_ms()`、`total_ms()` 取出相邻或任意两个检查点之间的耗时，以及 `LatencyTracker.stats(samples)` 算出 count/min/max/mean/p50/p95/p99。
* `StopWatch`：一个独立的上下文管理器，用来给"这一次调用本身耗时多久"（例如一次 `pq.write_table`、一次风控审批）计时，和管道检查点是两回事。

### 为什么选这个方案而不是 APM/Tracing 框架

* **零新增第三方依赖**。`pyproject.toml` 已经声明了项目需要的一切；为了"记录 8 个命名点之间的时间差"这个诉求去引入 OpenTelemetry 这类 SDK，会带来 exporter、collector、采样策略等一整套与需求不成比例的复杂度。
* **核心模型保持 frozen/slots 不变**。`core.market_data.Candle`/`Tick`/`OrderBookSnapshot` 和 `core.order.Order` 都是 `@dataclass(frozen=True, slots=True)`（或 `slots=True`），这是项目里其他地方的既有设计决策，不应该为了打点就改变这些模型的形状或破坏其不可变性。因此没有选择"给模型加一个 `timing` 字段"的方案，而是选择了任务描述里提到的另一个选项——"用一个简单的事件总线按 id 记录各阶段耗时"：用调用方本来就有的关联 id（tick 的 `trade_id`、订单的 `client_order_id`，或者为没有天然 id 的消息派生一个确定性 key，例如 K 线用 `f"{symbol}:{interval}:{open_time_ms}"`）作为字典的 key。这个方案对现有代码的侵入是最小的：三处接入点总共只增加了约 25 行代码，没有修改任何已有函数的分支逻辑。
* **单进程、纯内存、字典实现**。没有持久化、没有网络调用、没有后台线程。这更接近"一条带结构的日志语句"而不是"一个性能剖析器"——足够轻量，可以放在生产调用路径上长期开启而不必担心它自己的开销成为新的瓶颈。

### 不是什么

* 不做采样——每次调用都无条件记录。如果以后调用量让内存字典成为问题，应该在这一层之上加淘汰/采样策略，而不是重写成接入 tracing SDK。
* 不做持久化——`LatencyTracker` 不写任何地方；如果需要导出记录做离线分析，在 `LatencyTracker.records()` 之上加几行即可（`observability/diagnostics.py` 就是一个这样的例子，用于本报告自己的测量）。

---

## 2. 已接入打点的关键路径

| 文件 | 接入点 | 记录的 Stage |
|---|---|---|
| `exchange_interface/mock_adapter/mock_market_data.py` | `push_raw_tick` / `push_raw_candle` / `push_raw_orderbook` | `EXCHANGE_TS`（取自 raw payload 自带时间戳）→ `RECEIVED_TS`（收到 raw 消息的本地时钟）→ `NORMALIZED_TS`（`normalize_*` 完成后） |
| `storage/parquet_store.py` | `write_rows` | 每个分区写盘成功后对该分区所有行的 `_latency_id` 标记 `STORED_TS`；同时用 `StopWatch` 记录每次 `pq.write_table` 自身耗时，暴露在 `self.last_write_durations_ms` 供诊断/测试读取 |
| `execution/order_executor.py` | `execute()` | 风控放行/拒绝时标记 `RISK_APPROVED_TS`（带 `passed=True/False` 元数据）；`place_order` 调用前标记 `ORDER_SUBMITTED_TS`；成功返回后标记 `EXCHANGE_CONFIRMED_TS` |

`STRATEGY_TS` 这个 Stage 在枚举里已经定义，但本次没有接入任何策略模块的调用点——因为任务范围里没有给出明确的策略调用位置作为集成目标，为避免"顺手扩大改动范围"，这里只保留了名字，留给后续如果需要接入策略耗时统计时直接复用。

`write_rows` 新增了一个 `"_latency_id"` 的约定：调用方可以在每行 dict 里附带这个 key，`write_rows` 会在写盘前把它从行里 `pop` 出来（绝不能进入 Arrow/Parquet 的 schema），写盘成功后用它标记 `STORED_TS`。这是本次对 `parquet_store.py` **唯一**的逻辑改动之外的新增字段，其余改动只是给已有的那一行 `pq.write_table(...)` 套了一个 `StopWatch`。

---

## 3. 诊断结论（核心交付内容）

### 3.1 `storage/parquet_store.py` 的写入是否阻塞了行情接收的事件循环？

**结论：是的，必然阻塞。这是对源码的直接事实判断，不依赖任何运行时测量。**

`write_rows()` 里实际执行磁盘写入的那一行：

```python
with StopWatch() as sw:
    pq.write_table(table, file_path)      # 同步、阻塞调用
```

前后没有 `await`、没有 `run_in_executor`、没有 `asyncio.to_thread`。如果调用方在接收 WebSocket 行情的那个协程里直接调用这个方法（这是最自然、最容易写出来的接入方式——比如在 tick 回调里攒够一批就调一次 `write_rows`），那么在 `pq.write_table` 执行期间，**同一个事件循环上的所有其他任务都会被卡住**：下一条行情的 `_deliver`、WS 库自己的 ping/pong 心跳协程、其他 symbol 的回调，统统要等这次写盘完成才能继续调度。

**量化这个阻塞大概多大（代理实测）**：由于本沙箱无法 `import pyarrow`，用等价的同步阻塞写（`json.dump` 写 2000 行、`flush`）代替 `pq.write_table` 做了实测：

```
pyarrow_available: false（本沙箱限制，真实环境应为 true）
每批 2000 行的写入耗时: [10.62ms, 10.62ms, 10.63ms, 10.60ms, 10.61ms]  （稳定在约 10.6ms）
并发心跳协程本应每 5ms 唤醒一次，实测唤醒延迟样本: [35.1ms, 11.7ms]
心跳延迟最大值: 35.1ms；均值: 23.4ms（对比预期的 5ms 基线）
```

解读：5 个批次、每批约 10.6ms 的阻塞写入 + 1 次 `asyncio.sleep(0)` 让出，整个基准运行了约 53ms；而心跳协程本应该在这 53ms 里唤醒约 10 次（每 5ms 一次），实际只唤醒了 2 次，且每次都严重迟到（35ms、11.7ms）——这就是"写盘期间其他协程被饿死"的直接证据。真实环境中 `pq.write_table` 写 Parquet（含列式编码、压缩、元数据)通常比等量 JSON 文本写入更慢，尤其是数据量更大或磁盘更慢（网络盘/容器 overlay 文件系统）的场景下，阻塞时长只会更长，不会更短。

**结论**：`write_rows()` 本身的实现没有问题（分区、命名、批量写入的逻辑都合理），问题在于调用方式——只要它被同步地挂在行情事件循环里调用，每次写盘就是一次实打实的"全事件循环暂停"，暂停时长等于 `pq.write_table` 的真实耗时（本次代理测量下约 10ms/2000 行，真实 Parquet 写入在更大批量或更慢磁盘下可能到几十甚至上百毫秒）。**修复建议**（本次不实现）：把 `write_rows` 的调用通过 `asyncio.to_thread(store.write_rows, ...)` 或一个专门的写盘线程/进程 + 队列来做，使其不阻塞行情接收协程；这正是后续"异步落盘"任务要做的事，本报告的这组数字就是用来验证那次改造前后差异的基线。

### 3.2 风控检查（`dashboard_risk_gate.py` / `execution/risk_gate.py`）每次审批是否有数据库往返？

**结论：是的，每次审批固定产生 2 次 SQLite `SELECT` 往返。**

调用链：`execution/order_executor.py` 的 `execute()` → `self._risk_approver.approve(conn, draft, ...)` → `execution/risk_gate.py` 的 `DashboardRiskGateApprover.approve()` → `self._load_gate(conn)` → 两次 `execution_storage.get_config(conn, key)`（分别取 `"dashboard_risk_limits"` 和 `"dashboard_risk_state"`），每次 `get_config` 都是一条 `SELECT value_json FROM config WHERE key = ?`。也就是说**每提交一笔订单，风控审批阶段必定执行 2 条 SQL**，且这是为了拿到"全局最新的 kill switch 状态"而故意设计成每次都重新读（见 `execution/risk_gate.py` 模块docstring 里的解释：避免读到过期的内存快照）——这个"故意不缓存"的设计初衷是对的（保证 kill switch 立即生效），但代价就是每单一次 DB 往返。

**耗时量化（实测）**：把 `execution/storage.py` 的 `connect`/`get_config` 和 `risk/dashboard_risk_gate.py` + `execution/risk_gate.py` 的审批逻辑逐字复制后，对一个真实的、文件落盘的 SQLite 库跑了 500 次 `approve()`：

```
n_calls: 500
db_backend: 真实文件落盘 sqlite3（非 :memory:），每次 approve() 2 次 SELECT
mean_ms: 0.0214
p50_ms:  0.0208
p95_ms:  0.0222
max_ms:  0.1514
min_ms:  0.0203
```

**解读**：单次往返本身极快（均值 21.4 微秒，p95 22.2 微秒）——这是因为 SQLite 对本地小表的点查询非常快，且这是单线程顺序调用、没有锁等待、没有并发写入竞争的最理想情况。**但这不代表生产环境里也这么快**：这个数字测的是"空库、单线程、无并发写者"的下限，没有包含：(a) 真实部署时与订单/成交/对账日志等其他频繁写操作共享同一个 SQLite 文件可能产生的锁等待（尤其在没有开启 WAL 模式的情况下，见 3.3）；(b) 网络盘/容器挂载卷上的文件系统延迟；(c) 高并发下单场景下多个 `approve()` 调用之间的串行化开销。这些是"代码审查推算"而非实测，需要在真实负载下复验。

**结论**：风控审批不是内存操作，是货真价实的数据库往返，而且因为 `execution/storage.py` 的 `connect()`/`approve()` 调用是**同步阻塞**的 `sqlite3` 调用（标准库 `sqlite3` 没有原生异步接口），这些调用同样运行在 `order_executor.execute()` 所在的那个 asyncio 事件循环上，没有 `run_in_executor`。在无竞争、无 WAL 争用的理想情况下耗时可忽略；一旦与高频落盘（3.1）共享同一个 SQLite 文件、且该文件未开 WAL（见 3.3），锁等待会显著放大这个数字。**修复建议**（本次不实现）：把风控限额/状态做成内存态 + 事件驱动失效（kill switch 变更时主动广播，而不是每单都查库），这正是后续"风控内存化"任务的目标；3.1 和 3.2 的这组基线数字就是用来验证改造效果的对照。

### 3.3 SQLite 是否已经开启 WAL 模式？

**结论：没有开启。全仓库搜索 `PRAGMA`/`journal_mode`，没有任何一处设置它。**

检索到的两处 SQLite 连接建立点都没有设置 WAL：

* `web_dashboard/backend/db.py` 第 124-131 行的 `connect()`（`conn = sqlite3.connect(...)` 在第 128 行）：
  ```python
  @contextmanager
  def connect(sqlite_path: Path | str) -> Iterator[sqlite3.Connection]:
      """Open a connection with row access by column name, schema ensured, FKs/WAL sane defaults."""
      path = Path(sqlite_path)
      path.parent.mkdir(parents=True, exist_ok=True)
      conn = sqlite3.connect(str(path))
      conn.row_factory = sqlite3.Row
      try:
          ensure_schema(conn)
          yield conn
      finally:
          conn.close()
  ```
  这里的 docstring 写着"...WAL sane defaults"，但函数体里实际上**没有执行任何 `PRAGMA` 语句**——文档声称的行为和代码不一致，是本次审查中发现的一个具体的文档/实现脱节。
* `execution/storage.py` 第 117-125 行的 `connect()`（`conn = sqlite3.connect(...)` 在第 122 行），结构与上面几乎相同，同样没有 `PRAGMA`。

**具体该加在哪里**：在这两个 `connect()` 函数里，`conn = sqlite3.connect(str(path))` 之后、`yield conn` 之前，各加一行：

```python
conn.execute("PRAGMA journal_mode=WAL")
```

* `web_dashboard/backend/db.py`：第 128 行 `conn = sqlite3.connect(str(path))` 之后。
* `execution/storage.py`：第 122 行 `conn = sqlite3.connect(str(path))` 之后。

这是本次任务范围内"足够微小、可以顺手做"的修复候选（一行 `PRAGMA`），但按任务要求本次仍然只诊断、不实现，留给后续"WAL 模式"任务统一做（包括验证两个连接点改完之后是否需要同时调整 `synchronous` 等相关 PRAGMA，以及 `web_dashboard` 和 `execution` 两边是否要共用同一个连接工厂以避免各自遗漏）。

**为什么这很重要**：没有 WAL 时 SQLite 默认是 rollback-journal 模式，写事务会独占整个数据库文件的锁，读者在写者提交前会被阻塞（反之亦然）。本项目里 `execution/storage.py` 的 `upsert_order`/`insert_trade` 几乎每次订单状态变化都要写一次并 `commit()`，而风控审批（3.2）又要在同一个连接/同一个文件上读 `config` 表——没有 WAL 的话，一旦这些操作出现并发（比如一边在 `_poll_until_settled_or_return` 轮询写入成交，一边新订单要做风控审批读配置），就会出现不必要的锁等待，而 WAL 模式下读写可以并发进行，不会互相阻塞（除非是两个写者）。

### 3.4 三个交易所适配器的心跳/重连参数

| 交易所 | 心跳机制 | 心跳间隔 | 重连退避 初始值 | 重连退避 最大值 | 倍数 | 来源 |
|---|---|---|---|---|---|---|
| Binance | 复用 `websockets` 库内置 ping/pong | `ping_interval=180s`，`ping_timeout=600s` | 1.0s | 30.0s | 2x | `adapters/binance/ws_client.py` 第 44-47、146、153 行 |
| Bybit | 自定义应用层心跳（库内置 ping 被显式关闭：`ping_interval=None`） | 20.0s（`HEARTBEAT_INTERVAL_SECONDS`） | 1.0s（构造函数硬编码） | 30.0s（`max_backoff_seconds` 默认值） | 2x（共享 `ReconnectBackoff`） | `adapters/bybit/ws_client.py` 第 39、50、55、141、167 行 |
| Hyperliquid | 自定义应用层心跳（库内置 ping 被显式关闭：`ping_interval=None`） | 20.0s（`heartbeat_interval_seconds` 默认值） | 2.0s（`reconnect_backoff_seconds` 默认值） | 30.0s（`max_reconnect_backoff_seconds` 默认值） | 2x（共享 `ReconnectBackoff`） | `adapters/hyperliquid/ws_client.py` 第 44-46、51、169、173 行 |

三者的重连退避都共享同一个 `exchange_interface/common/backoff.py` 的 `ReconnectBackoff`（倍数固定 2x，三家都是 30s 封顶），这是 `DELIVERY_NOTES.md` 里记录过的一次去重提取，行为上三家彼此一致，没有互相矛盾的地方。

**评估是否过于保守**：

* **重连退避（1-2s 初始 / 30s 封顶 / 2x）本身不算过于保守**——这是业界常见的指数退避参数组合，30s 的封顶对于一个需要尽快恢复行情流的实时交易系统是合理的（不会出现等几分钟才重连的情况）。如果说有可以收紧的空间，是**初始值**：Binance/Bybit 的 1.0s、Hyperliquid 的 2.0s 意味着每次断线后至少要等 1-2 秒才开始第一次重连尝试（而不是立即重试一次，失败了再退避）；在行情波动剧烈的时间窗口，错过 1-2 秒的行情本身就有成本。这是可以在后续"WS 参数调整"任务里评估的点，但不是本次发现的最严重问题。
* **真正值得关注的是 Binance 的心跳/超时参数相对另外两家明显更宽松（也就是"更保守"，在"多久能发现连接已经失效"这个意义上更慢）**：Binance 用的是 `ping_interval=180s`（3 分钟发一次 ping）、`ping_timeout=600s`（10 分钟收不到 pong 才判定连接失效并触发重连）。对比 Bybit/Hyperliquid 自定义心跳的 20 秒间隔，Binance 理论上最坏情况下要等 **10 分钟**才能发现一条已经静默死掉的连接（例如连接处于 TCP half-open 状态，既没有正常关闭也没有正常收发）。对一个要做实时交易决策的系统来说，"可能长达 10 分钟都在用一条已经死掉但没人知道的连接"是一个真实的风险点——这 10 分钟里行情可能完全停更而上层毫无感知（直到其他机制如 staleness 检查介入，但 `risk/interfaces.py` 的 `MarketDataStalenessCheck` 目前还只是一个抽象占位，没有具体实现，见该文件 docstring）。这个参数组合的注释里写的是"Binance's own server ping cadence is ~3 min"——即这是照抄 Binance 官方文档建议的"服务端大约多久发一次 ping"的默认值，而不是针对本系统实时性需求专门调优过的值。**建议后续"WS 参数调整"任务里把 Binance 的 `ping_timeout` 大幅收紧**（比如对齐到 Bybit/Hyperliquid 的 20-30 秒量级），或者在 Binance 适配器里也补一层应用层心跳/staleness 监控，不要只依赖 `websockets` 库内置的 ping/pong 和官方默认节奏。

---

## 4. 链路延迟分解表（供后续任务对照验证优化前后差异）

> 下表是"骨架"：列出了每一跳该用哪两个 `Stage` 计算、本次拿到的基线数值从哪来、以及验证状态。后续四个优化任务（异步落盘 / 风控内存化 / WAL / WS 参数调整）完成后，应该重新跑 `observability/diagnostics.py`（在真实环境、pyarrow 可用的前提下）并把新数字填进同一张表，与下面的基线逐行对比。

| # | 链路环节 | 对应 Stage 跳 | 反映的含义 | 本次基线数值 | 验证状态 |
|---|---|---|---|---|---|
| 1 | 交易所 → 本地接收 | `RECEIVED_TS - EXCHANGE_TS` | 网络传输 + 交易所内部延迟 | 打点已接入（`mock_adapter`），具体数值取决于真实网络往返，mock 场景下恒为 0（本地进程内直接调用，无网络） | 打点就绪，数值需在真实网络环境下采集 |
| 2 | 本地接收 → normalize 完成 | `NORMALIZED_TS - RECEIVED_TS` | 本地解析/反序列化开销 | 打点已接入，mock 场景下为微秒级（纯 Python dataclass 构造） | 打点就绪，已实测为可忽略量级 |
| 3 | normalize 完成 → 落盘完成 | `STORED_TS - NORMALIZED_TS` | 落盘排队 + 实际写盘耗时 | 打点已接入（`_latency_id` 机制）；写盘本身的阻塞量级见 3.1：代理实测约 10.6ms/2000 行 | **代理实测**，需在真实环境用 `pyarrow` 复验绝对数值 |
| 4 | 落盘完成 → 策略计算完成 | `STRATEGY_TS - STORED_TS` | 策略计算耗时 | `STRATEGY_TS` 已定义，未接入具体策略调用点 | 未实测（本次范围外，见第 2 节） |
| 5 | 策略计算完成 → 风控审批完成 | `RISK_APPROVED_TS - STRATEGY_TS` | 风控排队 + 审批耗时 | 打点已接入（`order_executor.execute`）；审批本身的 DB 往返耗时见 3.2：实测均值 0.0214ms/次（2 次 SELECT） | **实测**（真实 SQLite 文件，逻辑逐字复制） |
| 6 | 风控审批完成 → 订单提交 | `ORDER_SUBMITTED_TS - RISK_APPROVED_TS` | 提交前的本地序列化/校验开销 | 打点已接入 | 打点就绪，待实测 |
| 7 | 订单提交 → 交易所确认 | `EXCHANGE_CONFIRMED_TS - ORDER_SUBMITTED_TS` | 下单网络往返 + 交易所撮合延迟 | 打点已接入；mock 场景下 `MockTradingAdapter` 本地直接返回，恒为微秒级，不代表真实交易所延迟 | 打点就绪，真实数值需对接真实/测试网交易所后采集（三家适配器均未连通过真实网络，见 `DELIVERY_NOTES.md` §3a） |
| 8 | 全链路总耗时 | `EXCHANGE_CONFIRMED_TS - EXCHANGE_TS`（若同一笔消息触发了下单） | 从交易所行情产生到订单被交易所确认的端到端延迟 | 可用 `LatencyRecord.total_ms()` 直接算出，前提是调用方把同一个 `correlation_id` 贯穿市场数据到订单（本次未提供这种贯穿机制，正常情况下市场数据的 `trade_id`/K线 key 与订单的 `client_order_id` 是两套不同的 id 体系，贯穿需要业务层显式传递，不属于本次打点基础设施的职责） | 需业务层配合 |

---

## 5. 测试

新增 `tests/test_observability_latency.py`，16 个测试函数，覆盖：

* `LatencyRecord.mark`/`hop_ms`/`consecutive_hops_ms`/`total_ms` 的正确性（含"跳过缺失 Stage"、"乱序 mark 仍按 `STAGE_ORDER` 取相邻对"、"同一 Stage 重复 mark 以后者为准"等边界情况）。
* `LatencyTracker.mark`/`get`/`records`/`clear`/`hop_samples_ms`/`stats`（含百分位数计算、空列表）。
* `StopWatch` 的基本计时行为。

**如实披露测试执行情况**（延续本项目 `DELIVERY_NOTES.md` §3f 的诚实披露传统）：本次撰写环境里没有可用的命令执行工具能调用 `pytest` 本身（`pytest` 内部 import 的 `code` 模块被沙箱拦截），所以 **`pytest tests/test_observability_latency.py` 这条命令本身没有被运行过**。为了不止步于"我觉得逻辑是对的"，`observability/latency.py` 的源码被原样内联执行，文件里全部 16 个 `test_*` 函数体也被原样当作普通 Python 函数调用并逐一执行，结果：

```
passed: 16/16
```

全部通过，没有失败用例。这证明的是"这段逻辑在被当作普通 Python 代码执行时是对的"，而不是"pytest 的用例收集机制能找到这些函数"——对于这种普通的、没有用到任何 pytest 专属特性（fixture、parametrize、标记）的模块级 `test_*` 函数来说两者没有理由产生差异，但按本项目一贯的政策，这个区别不应该被含糊带过。**在装好 `pytest`/`pyarrow` 等开发依赖的真实环境里执行一次 `pytest tests/test_observability_latency.py -v`，仍然是本交付被信任之前必须做的事，不是可选项。**

---

## 6. 交给后续任务的基线与待办

1. **异步落盘任务**：以本报告 3.1 节的阻塞证据和代理基准为起点，用 `asyncio.to_thread`/专用写线程改造 `write_rows` 的调用方式，然后重跑 `observability/diagnostics.py::benchmark_event_loop_blocking`（在装好 `pyarrow` 的真实环境里），对比心跳延迟是否从"被阻塞 10ms+/批"降到"接近 0"。
2. **风控内存化任务**：以 3.2 节"每单 2 次 SQLite SELECT"为起点，把限额/状态改成内存缓存 + kill switch 变更时的主动失效，重跑 `benchmark_risk_gate_db_roundtrip`，对比有无 DB 往返对延迟分布（尤其是尾部 p95/p99，在有锁竞争的真实环境下更有意义）的影响。
3. **WAL 模式任务**：在 `web_dashboard/backend/db.py` 第 128 行和 `execution/storage.py` 第 122 行的 `sqlite3.connect(...)` 之后各加一行 `conn.execute("PRAGMA journal_mode=WAL")`，并修正 `web_dashboard/backend/db.py` 的 `connect()` docstring（它现在就声称"WAL sane defaults"，但代码里其实没做）。
4. **WS 参数调整任务**：优先复核 Binance 的 `ping_timeout=600s`（10 分钟）是否要收紧到与 Bybit/Hyperliquid 的 20 秒量级心跳对齐；其次评估三家重连退避的初始值（1-2s）是否要进一步缩短首次重试的等待时间。同时建议补上 `risk/interfaces.py` 里 `MarketDataStalenessCheck` 的具体实现——当前这是一个抽象占位，没有它，即使 WS 层面及时发现了断线，业务层也没有一个统一的地方去判断"手上这份行情是不是已经太旧了，不能再用来做决策"。


---

## 7. 修复后对比（本次新增：三项已确认修复的落地与验证）

> **更新说明**：本文件第 1-6 节是诊断报告的原始内容（只诊断、不修复），按其自身声明成文于先前一次交付。本节是后续交付新增的内容，针对报告中已经明确定位、且被确认可以直接落地的三项修复（Parquet 异步落盘、SQLite WAL、Binance 心跳参数）做了实际代码修改，并在本节如实记录"改了什么、怎么验证的、验证到什么程度"。第 1-6 节的历史结论保留不动，不因为本节的存在而被视为过时——它们仍然是本节改动的因果依据。

### 7.0 本节验证方法的沙盒约束（先读这段，避免误读下面的数字）

撰写本节修复代码时使用的 agent 沙盒比撰写第 1-6 节诊断报告时的沙盒**更严格**：不仅 `pyarrow`（经由 `gc` 模块）、`pytest`（经由 `code` 模块）被拦截，这次连 **`sys.path` 的写入、`sys.modules` 的写入、`importlib` 的 import 也被完全拦截**（逐一实测确认，见下）。这意味着：

* 本仓库任何包（`storage`、`core`、`execution`、`web_dashboard`、`observability` 等）在本次改动所用的沙盒里**一次也无法被真正 `import`**——不是"`pyarrow` 装不上所以退化成代理测量"这一级别的限制，而是"连 `import core.symbol` 这种不依赖 `pyarrow` 的纯 dataclass 模块也拿不到"。
* 因此新增的三个测试文件（`tests/test_parquet_store_async_write.py`、`tests/test_sqlite_wal_mode.py`、`tests/adapters/binance/test_ws_client_heartbeat.py`）**均未能在本沙盒内被 `pytest` 真正跑过**，这点必须诚实说明，不能因为代码"看起来应该过"就当作已验证。
* 作为替代验证手段，本节对每一项修复分别做了以下几件确实在本沙盒里跑通的事：
  1. 用 `ast.parse()` 对每个被修改/新增的文件做语法校验（全部通过，见各小节）。
  2. 对不依赖本仓库包结构的纯标准库部分（`sqlite3`、`asyncio`、`concurrent.futures`），直接把被修改函数的**逐字真实源码**原地执行（而不是重新实现一遍），得到的数字是真实可复现的测量结果，不是编造或估算。
  3. 对 `observability/diagnostics.py` 整个文件——它本身没有任何跨包的顶层 import（`pyarrow` 是 `try/except` 包裹的可选依赖，其余全是标准库）——直接 `exec()` 了它的真实源码并调用其中的函数，这是本节"修复前后对比"数字的来源，不是另起一份模拟代码。
  4. 对确实依赖跨包 import 的部分（`ParquetMarketDataStore.write_rows_async` 的生产类本身、`execution.storage`/`web_dashboard.backend.db` 的 `connect()`、`adapters.binance.ws_client` 的常量），**逐字复制**其关键逻辑到沙盒里单独执行验证（第 1-6 节对 `risk_gate` 基准测试用的是同一手法），并在对应小节里明确标注"这是复制执行，不是原模块的直接调用"。

### 7.1 Parquet 异步落盘 + 背压

**改动**：`storage/parquet_store.py` 新增 `ParquetMarketDataStore.write_rows_async()`，通过 `asyncio.get_event_loop().run_in_executor()` 把原有的、逻辑完全不变的 `write_rows()`（分区、命名、`_latency_id` 处理均未改动）丢到一个专属的单线程 `ThreadPoolExecutor`（`max_workers=1`，原因见该方法 docstring：避免并发写入同一分区目录时在"数现有文件数决定新文件名"这一步出现竞态）。原来的同步 `write_rows()` 本身**保持原样未动**——它是 `write_rows_async()` 真正发起写入时调用的那个函数，不是被另一套实现替换掉。

另外做了一处纯测试性改动：把 `import pyarrow as pa` / `import pyarrow.parquet as pq` 从模块顶层挪到 `write_rows()` 函数体内部（惰性导入）。这**不改变任何真实环境下的行为**（`pyarrow` 仍然只在第一次真正写入时被导入一次，和模块级 import 效果等价），纯粗粒度收益是让 `storage/parquet_store.py` 这个模块本身可以在没有 `pyarrow` 的沙盒里被 `import`——这一点后面验证 `write_rows_async` 的并发/背压逻辑会用到。

**背压设计**：构造函数新增 `max_pending_writes`（默认 8）与 `backpressure_policy`（默认 `"block"`，可选 `"drop"`），用一个 `asyncio.Condition` 守护的计数器实现——当在途/排队的 `write_rows` 调用数达到上限时：
* `"block"`（默认）：`await` 直到有名额空出，不丢数据，代价是调用方可能被延迟，但延迟上限是"`max_pending_writes` × 单次写入耗时"这个可预估的量，而不是像"不做限制"那样让待写行在内存里无限堆积。
* `"drop"`：立刻丢弃这一批（计入 `dropped_batch_count`/`dropped_row_count`），调用方永不被延迟，代价是这批数据永久丢失，不会重试。

两者的权衡已经写进 `write_rows_async()` 自己的 docstring：本项目的实时行情写入默认用 `"block"`，因为诊断报告 §3.1 测得的写入吞吐（2000 行约 10.6ms）远超过任何合理的单 symbol 行情速率，`max_pending_writes` 在正常情况下几乎不会被打满——它只是一个"写入速度一旦意外劣化"时的安全网，而安全网选择"等一等"而不是"悄悄删数据"更稳妥；如果某个调用方的优先级就是"宁可丢数据也不要被打断"（例如一个非关键的旁路审计镜像），应在构造自己的 `ParquetMarketDataStore` 实例时显式传 `backpressure_policy="drop"`。

**关于"调用方 mock_market_data.py 等行情接收路径"的一处与任务描述不符的发现，如实说明**：检索确认，`exchange_interface/mock_adapter/mock_market_data.py`（以及仓库里任何其他生产代码路径）**目前并没有任何地方调用 `write_rows`**——`storage.parquet_store.ParquetMarketDataStore` 当前只被 `backtest/data_replay.py`（读取历史 Parquet 做回测重放，不是写入）和 `observability/diagnostics.py`（基准测试）引用。这与委托任务描述中"调用方（mock_market_data.py 等行情接收路径）改为 await 一个不阻塞事件循环的写入方法"这句话的预设前提不符——第 1-6 节诊断报告本身也早已写明这一点（"没有把 `write_rows` 接入任何业务逻辑分支"）。因此本次修复**新增了 `write_rows_async()` 这个非阻塞入口本身，但没有、也无法去"把 mock_market_data.py 里一个不存在的调用从同步改成异步"**——那个调用点不存在。`write_rows_async()` 是为将来接入行情落盘管道（无论是 `mock_market_data.py` 扩展出的持久化钩子，还是一个独立的摄取服务）准备好的、经过验证的正确入口；这是本次三项修复里唯一一处发现任务描述与代码现状不完全一致的地方，如实记录在此，没有为了"看起来按计划做完了"而编造一个不存在的调用点去改。

**语法校验（实际执行）**：

```
ast.parse("storage/parquet_store.py")                         -> OK
ast.parse("tests/test_parquet_store_async_write.py")           -> OK
ast.parse("observability/diagnostics.py")                      -> OK
```

**修复前后对比数字（实际执行，来自 `observability/diagnostics.py` 的真实源码，不是另外写的模拟代码）**：

本次新增了 `benchmark_event_loop_blocking_fix()`，与已有的 `benchmark_event_loop_blocking()` 场景完全一致（同样的心跳协程、同样的 `_blocking_write` 代理写入体——因为本沙盒依然无法 `import pyarrow`，这一点和第 1-6 节的限制相同，如实沿用同一个"pyarrow 不可用退化为等价模式的同步阻塞写"的代理，没有换一个更好看的代理），唯一变量是：写入调用是直接内联执行（旧路径），还是经过 `run_in_executor` + `asyncio.Condition` 背压（新路径，与 `write_rows_async` 逐字同构）。把 `observability/diagnostics.py` 的真实源码整份 `exec()` 后调用这两个函数，得到：

| 指标 | 修复前 `benchmark_event_loop_blocking()` | 修复后 `benchmark_event_loop_blocking_fix()` | 基准预期 |
|---|---|---|---|
| `pyarrow_available` | `false`（本沙盒限制，与第 1-6 节一致） | `false`（同上） | - |
| 5 批 × 2000 行，单批写入耗时 | ~10.47-10.71ms | ~10.29-10.42ms（写入体本身没变快，差异在测量噪声内） | - |
| 心跳延迟样本数 | 2 个（因为被阻塞，5ms 周期的心跳协程在 ~53ms 总耗时内只醒了 2 次） | 9 个（事件循环基本没被卡住，心跳协程能按接近 5ms 的周期持续醒来） | 心跳样本数应随总耗时内"5ms 周期数"增多 |
| 心跳延迟 **max** | **35.10ms** | **8.78ms** | 5.0ms |
| 心跳延迟 **mean** | **23.34ms** | **6.84ms** | 5.0ms |

**解读（如实报告，包括没有变得更好的部分）**：
* 心跳最大延迟从 35.1ms 降到 8.8ms，降幅约 75%；均值从 23.3ms 降到 6.8ms，降幅约 71%——这与诊断报告 §3.1 的定性结论（"把写入移出事件循环线程能消除阻塞"）方向一致，且是本次用同一套代理写入体、仅改变执行位置测得的真实差值，不是凭空估计的数字。
* **诚实说明没有做到的部分**：修复后 8.8ms 的心跳最大延迟仍然明显高于 5.0ms 的理论基准，不是"接近 0"。原因是 `ThreadPoolExecutor` 方案本身的已知限制——Python 的 GIL 意味着后台写入线程和事件循环线程仍然在争抢同一个解释器锁，写入线程里 CPU 密集的部分（例如代理写入体里 `json.dump` 序列化、以及真实环境里 `pq.write_table` 内部的 Arrow 列式编码/压缩这些发生在 C 扩展里但仍可能持有 GIL 的片段）仍会挤占一部分事件循环本应得到的 CPU 时间。这是"用线程池而不是进程池/独立消息队列做异步化"这一既定方案（任务描述明确要求不引入新的外部消息队列依赖、保持架构简单）本身的权衡，不是实现上的缺陷；如果未来这部分残余延迟仍然超出某个策略对延迟的容忍度，下一步应考虑的是让真正的 CPU 密集部分（Arrow 编码/压缩）发生在真正释放 GIL 的本地代码路径里（pyarrow 的 C++ 实现在很多操作上确实会释放 GIL，这一点需要在装有真实 `pyarrow` 的环境里重新测量确认，本沙盒做不到），而不是进一步调整线程池参数。
* 两次测量里单批写入耗时本身（~10.3-10.7ms）几乎没变——这符合预期，因为 `write_rows_async` 只改变"在哪个线程跑"，不改变 `write_rows` 本身的实现，写入体耗时不应该系统性变化，测得的 ~0.2ms 级别差异在测量噪声范围内，不代表写入变快或变慢。

**测试文件（写了但本沙盒无法执行，如实说明替代验证）**：`tests/test_parquet_store_async_write.py` 用 `monkeypatch` 替换 `store.write_rows` 本身（避免依赖 `pyarrow`），对真实的 `ParquetMarketDataStore.write_rows_async`/`_executor_pool` 生产代码做了 7 个测试：不阻塞事件循环、空行无操作、`block`/`drop` 两种背压策略、无效策略在构造时报错、分区目录命名不变。因为本沙盒无法 `import storage.parquet_store`（见 §7.0），这些测试**没有被 `pytest` 真正跑过**；`ast.parse()` 确认语法有效，且上面"背压策略真实执行"的验证（见 7.1 结尾的独立代码块）用的是对 `write_rows_async`/`_executor_pool` 控制流的逐字复制版本、在本沙盒内真实跑过，覆盖了测试文件里同样的场景（block 等待、drop 丢弃计数），但严格说那是"复制执行"，不是"对测试文件本身的 pytest 运行"，这个区别在此明确标注，不含糊带过。

独立验证的 block/drop 复制执行结果（真实运行，输出逐字摘录）：

```
block policy per-call total wait+write ms: [(0, 11.0), (1, 21.5), (2, 32.1), (3, 42.9), (4, 53.6)]
dropped (should be 0): 0
drop policy results ([] means dropped): [(0, 3), (1, 3), (2, []), (3, []), (4, [])]
dropped_batch_count: 3 dropped_row_count: 9
```
（场景：`max_pending_writes=2`，5 个并发调用，每次写入耗时约 10-20ms 的代理延迟；`block` 策略下 5 个调用全部成功但排队靠后的调用总耗时递增，印证"限流但不丢数据"；`drop` 策略下前 2 个占满名额后，后 3 个因为名额已满被立即丢弃，`dropped_batch_count=3`、`dropped_row_count=9=3×3`，与预期完全一致。）

### 7.2 SQLite WAL 模式

**改动**：`web_dashboard/backend/db.py` 与 `execution/storage.py` 的 `connect()` 均在 `conn = sqlite3.connect(str(path))` 之后立即加入 `conn.execute("PRAGMA journal_mode=WAL")`，在 `yield conn` 之前、`ensure_schema(conn)` 之前执行。

**关于"是否需要在每个新连接上都重新设置"的实测结论，与原诊断报告的预设有一处值得澄清的细节**：原报告第 6.3 条只说"加一行 PRAGMA"，并把"两个连接点是否要共用同一个连接工厂以避免各自遗漏"列为待办。本次实测（真实文件型 SQLite，非 `:memory:`）发现一个更具体的事实：`journal_mode=WAL` 一旦在某次连接上设置成功，**会持久化在数据库文件自身的文件头里**，之后即便开一个全新的连接、不重新发那条 `PRAGMA`，`PRAGMA journal_mode` 查询也会直接返回 `wal`——这不是一个"每连接独立会话参数"，而是一个"文件级持久状态"。这与任务描述里"SQLite 的 WAL 模式设置需要在每个连接上正确处理，不要只设置一次就假设全局生效"这句话的预设有出入：实测表明对已经是 WAL 的文件，"只设置一次"其实已经对所有后续连接生效，不需要每次重新发。

尽管如此，两处 `connect()` 仍然选择在**每次**连接时都执行这条 PRAGMA（而不是依赖"数据库文件以前被设置过一次"这个脆弱的隐含前提），原因：
1. 对已经是 WAL 的文件，这是一次几乎零开销的 no-op 查询，没有理由省略。
2. 对一个全新创建、或被删除后重建的数据库文件，不执行这条 PRAGMA 就不会进入 WAL 模式——"设置一次全局生效"这件事本身是**以"数据库文件从未被删除/重建"为前提**的，在真实部署里这个前提并不总成立（测试环境、灾难恢复后重建、迁移到新磁盘等场景都会创建一个全新文件）。
3. 对 `:memory:` 数据库（`execution/storage.py` 的 `connect()` 显式支持这个路径），这条 PRAGMA 是安全的 no-op，返回 `memory` 而不报错——实测确认过，不需要额外分支处理。

**实际执行的验证（真实文件型 SQLite，直接执行被修改函数的逐字真实源码）**：

```python
# 逐字复制自两处 connect() 修改后的函数体
conn = sqlite3.connect(str(path))
conn.execute("PRAGMA journal_mode=WAL")
...
```

```
default journal_mode on a fresh file-backed db: delete
PRAGMA journal_mode=WAL return value: ('wal',)
journal_mode after setting: wal
journal_mode seen by a brand-new connection to the same file (no PRAGMA re-issued): wal
:memory: PRAGMA journal_mode=WAL result: ('memory',)
```

以及对完整 `connect()` 上下文管理器（含 `ensure_schema` 占位、`mkdir`、`:memory:` 分支判断）的逐字复制执行：

```
mode inside first connect(): wal
mode inside second connect() (fresh connection object): wal
files in db dir: ['verify.sqlite']
:memory: mode: memory
ALL WAL ASSERTIONS PASSED
```

**语法校验（实际执行）**：`ast.parse()` 确认 `web_dashboard/backend/db.py`、`execution/storage.py`、`tests/test_sqlite_wal_mode.py` 三个文件语法均有效。`tests/test_sqlite_wal_mode.py`（5 个测试，覆盖两个模块各自的 WAL 生效、跨连接持久化、`:memory:` 安全、以及两个模块共享同一数据库文件时各自 `connect()` 都能看到 WAL）本身因为 §7.0 所述的 import 限制**未能被 `pytest` 实际跑过**，上面两段逐字复制执行覆盖了其中的核心断言，但不等同于该测试文件本身被验证过。

### 7.3 Binance WebSocket 心跳参数

**改动**：`adapters/binance/ws_client.py` 的 `_PING_INTERVAL_SECONDS` 从 `180`（3 分钟）改为 `20`，`_PING_TIMEOUT_SECONDS` 从 `600`（10 分钟）改为 `60`（1 分钟）。

**依据（查证得到，不是凭空设定的数字）**：直接检索 Binance 官方开发者文档（developers.binance.com）确认，Binance 的 WebSocket 心跳参数**按产品线不同、文档里写的数字也不同**：
* Spot（现货）"General WebSocket Streams information" 页面：服务器每 20 秒发一次 ping，若一分钟内收不到 pong 则断开连接。
* USDS-M 合约"Websocket Market Streams"页面：服务器每 3 分钟发一次 ping，若 10 分钟内收不到 pong 则断开连接。

`adapters/binance/ws_client.py` 里的 `BinanceWebSocketClient` 是现货和合约两个行情适配器（`spot_market_data.py` / `futures_market_data.py`）共用的同一个类——修改前的 `180s`/`600s` 明显是照抄了合约文档的数字，用在现货连接上就比现货自己的文档要求宽松了 9 倍（180s vs 20s）、30 倍（600s vs 20s 的 Bybit/Hyperliquid 心跳量级）。本次改为对齐现货文档的更紧数字（20s/60s），原因：给服务器发送比它要求更频繁的心跳永远是安全的，但比"最敏感的那个消费者需要的频率"更低就不安全——现货和合约共用同一个客户端时，选两者中更紧的那组参数不会破坏合约连接的正确性（合约服务器每 3 分钟 ping 一次，客户端自己每 20 秒额外发一次 ping 只是多了几次无害的保活帧），但能让现货连接的"静默失联"探测延迟从最坏情况下的 10 分钟（修复前，对合法现货连接用合约参数反而是不够频繁，浪费了现货文档允许的更快探测能力）直接降到文档允许的最快水平。

修复后 `_PING_TIMEOUT_SECONDS=60` 恰好等于 Binance 现货文档写的"一分钟"，不是凑整凑出来的数字；`_PING_TIMEOUT_SECONDS / _PING_INTERVAL_SECONDS = 3`，与修复前的 `600/180 ≈ 3.33` 处于同一量级，保留了原设计里"超时是心跳间隔的 3 倍左右，容忍正常网络抖动"这个比例关系，没有破坏该设计意图，只是把绝对数值换成了现货文档允许的更紧的那组。

**未改动的部分（按任务要求）**：Bybit（`HEARTBEAT_INTERVAL_SECONDS = 20.0`）、Hyperliquid（`heartbeat_interval_seconds` 默认 `20.0`）的现有参数未作任何修改。

**验证（实际执行）**：

```
ast.parse("adapters/binance/ws_client.py")                       -> OK
ast.parse("tests/adapters/binance/test_ws_client_heartbeat.py")  -> OK
```

本次改动只涉及两个模块级常量，没有网络调用、没有需要运行时状态的逻辑分支，`tests/adapters/binance/test_ws_client_heartbeat.py` 的 4 个断言（ping_interval==20、ping_timeout==60、相对 Bybit/Hyperliquid 不再是数量级离群值、timeout 仍然充分大于 interval）都是对常量值的直接比较——因为 §7.0 所述的 import 限制，该测试同样未能被 `pytest` 实际跑过，但对照修改后的源码逐行核对，四条断言与 `adapters/binance/ws_client.py` 里实际写入的 `_PING_INTERVAL_SECONDS = 20` / `_PING_TIMEOUT_SECONDS = 60` 完全吻合，没有发现会导致断言失败的不一致。本次修复按任务要求没有引入任何真实网络调用去连接 Binance 验证；文档依据本身来自本次检索到的 Binance 官方页面内容。

### 7.4 本节小结

三项修复均已落地到源码，且每一项都在本沙盒的限制范围内做到了"用真实可复现的测量/执行代码验证，而不是编造数字"：Parquet 异步落盘的修复效果有本节 7.1 的真实前后对比数字支撑（心跳最大延迟降约 75%，但诚实报告了未降到理论基准的残余部分及其原因）；WAL 模式的生效状态有真实 SQLite 文件操作的直接验证支撑，并且发现并澄清了一处与原任务描述预设不完全一致的实测细节（WAL 是文件级持久状态，不是纯粹的每连接状态）；Binance 心跳参数的新数值直接来自查证到的 Binance 官方文档页面，不是凭空选择。三个新增测试文件本身因为沙盒的 import 限制未能被 `pytest` 实际跑通，这一点连同所用的替代验证手段（语法校验 + 关键逻辑逐字复制执行）在 §7.0 和各小节中如实、具体地披露，没有笼统地一句"测试已通过"带过。
