# Crypto Quant Framework

An exchange-agnostic crypto quant trading and research framework, currently
being upgraded incrementally from Python to a **Rust + Python hybrid
architecture** (see `docs/RUST_MIGRATION_PLAN.md`; P0 audit complete, P1 complete
and reviewed on `feature/rust-quant-engine` — see `docs/P1_REVIEW.md`, P2 public
market-data gateway implemented on the same branch).

The repository contains real implementations of unified `core/` data models,
exchange-agnostic interfaces, a mock adapter with fault injection, Binance /
Bybit / Hyperliquid market-data and trading adapters, backtest, execution,
risk gates, strategy library, portfolio optimization, observability,
notifications, and a web dashboard with an automated paper-trading runner.
Real exchange trading is **disabled by default** and requires explicit
opt-in flags; the default runner uses local paper trading with public
Binance price feeds. Known limitations and unverified items are documented
in `DELIVERY_NOTES.md` and `docs/ARCHITECTURE_AUDIT.md`.

If you are adding or modifying an exchange adapter, **read "How to add a new
exchange adapter" below before writing any code.**

---

## 1. Project layout

```
core/                        Unified data models (exchange-agnostic)
  timestamp.py                Timestamp (canonical UTC epoch-ms wrapper)
  symbol.py                   Symbol, MarketType (SPOT / LINEAR_PERPETUAL)
  precision.py                PrecisionRule, PrecisionSpec (tick/lot size rounding)
  contract.py                 ContractSpec, PerpetualDetails, FundingSchedule, MarginMode
  market_data.py              Candle, Tick, OrderBookSnapshot, FundingEvent
  order.py                    Order + OrderStatus state machine
  trade.py                    Trade (fill)
  position.py                 Position
  balance.py                  Balance

exchange_interface/          Exchange-agnostic abstract interfaces
  errors.py                    Unified exception hierarchy
  auth.py                       AuthStrategy abstraction (API key vs wallet signature)
  market_data_interface.py      MarketDataInterface (streaming feeds)
  trading_interface.py          TradingInterface (orders/positions/balances/rules)
  mock_adapter/                 Reference implementation + fault injection
    mock_state.py                 Shared in-memory exchange state
    mock_market_data.py           MarketDataInterface implementation
    mock_trading.py               TradingInterface implementation

storage/                     Persistence layer
  parquet_store.py             Partitioned Parquet writer (exchange/symbol/date)
  duckdb_query.py               DuckDB queries over Parquet (time windows, joins)
  sqlite_models.py              SQLAlchemy models (orders/trades/snapshots/config)
  alembic/                       Alembic migration environment + baseline migration

adapters/                    Real Binance / Bybit / Hyperliquid adapters
backtest/                    Historical candle replay + cost/fill model
execution/                   Order executor, reconciliation, auto_trader (paper default)
risk/                        Risk gates, limits, kill-switch integration
strategy/                    Strategy interfaces and concrete strategies
portfolio_optimization/      Portfolio weighting / optimization
observability/               Latency instrumentation and diagnostics
notifications/               Alert delivery channels
web_dashboard/               Web dashboard: performance/positions/orders/risk views,
                               semi-automatic rebalance and parameter tuning via a
                               mandatory preview->confirm flow, plus automated
                               paper-trading control. See web_dashboard/README.md.
rust/                        Rust workspace (P1: quant-core, quant-events,
                               quant-orderbook, quant-py via PyO3; P2:
                               quant-gateway, quant-binance, quant-hyperliquid,
                               apps/market-gateway)
docs/                        P0 audit reports and migration plan

tests/                       pytest suite (see "Testing" below)

pyproject.toml, Dockerfile, docker-compose.yml   Build/run configuration
```

## 2. Quick start

```bash
# with uv
uv sync --extra dev
uv run pytest tests/ -v
uv run mypy .

# or with plain pip in a venv
pip install -e ".[dev]"
pytest tests/ -v
mypy .

# or via Docker Compose (runs the test suite in a container)
docker compose up --build
```

No exchange credentials are required for offline tests or the default paper
trading runner — `docker-compose.yml` mounts only local volumes for the
SQLite file and the Parquet data directory. Credentials are only read by
adapters when explicitly configured for live/testnet trading.

---

## 3. The interface contract (read this before writing an adapter)

Everything above the adapter boundary (strategy, risk, execution, storage)
talks **only** to these four things:

1. **`core.*` data models** — `Symbol`, `ContractSpec`, `Candle`, `Tick`,
   `OrderBookSnapshot`, `FundingEvent`, `Order`, `Trade`, `Position`,
   `Balance`. An adapter's entire job is to translate your exchange's wire
   format into these models (inbound) and translate these models into your
   exchange's request format (outbound). No exchange-specific type should
   ever leak past the adapter.
2. **`exchange_interface.market_data_interface.MarketDataInterface`** —
   abstract streaming feed.
3. **`exchange_interface.trading_interface.TradingInterface`** — abstract
   order/account API.
4. **`exchange_interface.errors.*`** — the unified exception hierarchy
   every adapter must raise instead of letting native exceptions escape.
5. **`exchange_interface.auth.AuthStrategy`** — abstract credential/signing
   strategy.

### 3.1 What a new adapter must implement

For each exchange (Binance / Bybit / Hyperliquid), create a new top-level
package, e.g. `adapters/binance/`, with **at minimum**:

| File | Must provide |
|---|---|
| `auth.py` | A subclass of `exchange_interface.auth.AuthStrategy` implementing `sign()` and `identity()`. |
| `market_data.py` | A subclass of `exchange_interface.market_data_interface.MarketDataInterface` implementing all abstract methods: `connect`, `disconnect`, `subscribe_candles`, `subscribe_ticks`, `subscribe_orderbook`, `subscribe_funding`, `unsubscribe`, `add_connection_state_callback`, and the four `normalize_*` hooks. |
| `trading.py` | A subclass of `exchange_interface.trading_interface.TradingInterface` implementing `place_order`, `cancel_order`, `get_order`, `get_open_orders`, `get_positions`, `get_balances`, `get_trading_rules`, and (for perpetual support) overriding `set_leverage` / `set_margin_mode`. |
| `errors.py` | Mapping functions from this exchange's native error codes/HTTP statuses to `exchange_interface.errors.*` (see 3.2). |
| `symbols.py` (suggested) | Bidirectional mapping between the exchange's native symbol spelling and `core.symbol.Symbol`. |

Study `exchange_interface/mock_adapter/` as the worked example: it implements
every one of these responsibilities (minus real network I/O) and is kept
deliberately simple so the *shape* of a correct adapter is easy to see.

### 3.2 Error code mapping

Every adapter must catch its own exchange's exceptions/HTTP errors at the
adapter boundary and re-raise one of the types in `exchange_interface/errors.py`.
Application code (strategy/risk/execution) is written against these types
only and must behave identically regardless of which exchange raised them.

Mapping guide (also documented at the top of `errors.py`):

| Situation | Raise |
|---|---|
| HTTP 429 / exchange rate-limit business code | `RateLimitError` (set `retry_after_seconds` if the exchange provides it) |
| Insufficient balance/margin to place or maintain an order/position | `InsufficientBalanceError` |
| Referenced order id not found / already terminal | `OrderNotFoundError` |
| Unknown, delisted, or wrong-market-type symbol | `InvalidSymbolError` |
| Price/quantity/notional violates exchange trading rules | `InvalidOrderParamsError` |
| Connection refused / DNS failure / dropped socket | `NetworkError` |
| Request sent but no response within the expected time budget | `ExchangeTimeoutError` (subclass of `NetworkError`) |
| API key / signature / wallet-signature rejected | `AuthenticationError` |
| Anything else exchange-specific | `ExchangeError` (the base class) — preserve the native code/message on `raw_code` / `raw_message` for debugging, but still raise through this hierarchy |

**Never** let a native exception (`aiohttp.ClientError`, a raw
`binance.exceptions.BinanceAPIException`, etc.) propagate out of an
adapter method. Catch broadly at the boundary, map, and re-raise.

### 3.3 Authentication: API key vs. wallet signature

`exchange_interface.auth.AuthStrategy` is deliberately minimal — one
method, `sign(method, path, params) -> SignedRequest`, plus `identity()`
for logging. Both auth styles implement it the same way, just with
different internals:

* **Binance / Bybit (API Key + Secret):** implement a subclass, e.g.
  `BinanceHmacAuth(AuthStrategy)`, that HMAC-signs a canonical query/body
  string with the shared secret and returns the signature plus API key in
  `SignedRequest.headers` or `SignedRequest.query_params` (match whatever
  that exchange's endpoints expect).
* **Hyperliquid (wallet private-key signature):** implement
  `HyperliquidWalletAuth(AuthStrategy)` that takes the wallet's private
  key, builds the EIP-712 typed-data payload for the action, signs it with
  the wallet key, and returns the resulting signature object via
  `SignedRequest.body_extra` (Hyperliquid expects the signature merged into
  the JSON action payload, not a header). The `params` passed to `sign()`
  are exactly the action payload to be signed — your implementation decides
  how to serialize them into the exact typed-data structure Hyperliquid
  expects.

Because both are subclasses of the same `AuthStrategy`, `TradingInterface`
and `MarketDataInterface` implementations take an `AuthStrategy` in their
constructor and never need to know which concrete kind it is.

### 3.4 Spot vs. perpetual

One set of interfaces/models covers both market types:

* `core.symbol.MarketType` is `SPOT` or `LINEAR_PERPETUAL`.
* `core.contract.ContractSpec.perpetual` is `None` for spot and a required
  `PerpetualDetails` (margin mode, contract multiplier, funding schedule,
  maintenance margin rate, liquidation fee rate) for perpetual — enforced by
  `ContractSpec.__post_init__`.
* `core.position.Position` has perpetual-only fields (`leverage`,
  `margin_mode`, `liquidation_price`, `unrealized_funding`) that must stay
  `None` for a spot holding.
* `TradingInterface.set_leverage` / `set_margin_mode` default to no-ops —
  override them in a perpetual-capable adapter; spot-only adapters can
  leave the defaults.

### 3.5 Normalization hooks

`MarketDataInterface.normalize_candle/tick/orderbook/funding` are **abstract
methods**, not private helpers, specifically so you can unit-test your wire
format parsing with recorded raw JSON fixtures, independent of any network
or websocket mocking. Write these first, test them against real captured
payloads from your exchange's docs/sandbox, then wire them into your
`subscribe_*` methods.

---

## 4. Mock adapter: the reference implementation and test harness

`exchange_interface/mock_adapter/` is a complete, working implementation of
both interfaces, backed by an in-memory `MockExchangeState`. Use it to:

* Develop and test strategy/risk/execution code with zero network
  dependency.
* See a concrete, minimal example of what "implementing the interface"
  looks like end to end.
* Drive **fault injection** via `FaultInjectionConfig` to exercise error
  handling paths that are hard to trigger against a real exchange on demand:
  * `rate_limit_every_n_calls` — raises `RateLimitError` periodically.
  * `timeout_every_n_calls` — raises `ExchangeTimeoutError` periodically.
  * `partial_fill_ratio` — orders fill only partially, landing in
    `PARTIALLY_FILLED` instead of `FILLED`.
  * `duplicate_message_every_n` — re-delivers a streamed market-data
    message once, simulating duplicate delivery.
  * `disconnect_after_n_messages` — simulates a disconnect + auto-reconnect
    cycle, surfaced via `ConnectionState` callbacks.

## 5. Testing requirements

`tests/test_mock_adapter_contract.py` is the **contract test suite**. Any
new exchange adapter must pass an equivalent suite written against its own
`TradingInterface`/`MarketDataInterface` implementation before it is
considered done — at minimum, mirror these cases:

* Placing a market/limit order returns an `Order` in a valid state.
* Placing an order with a previously-used `client_order_id` is idempotent
  (returns the existing order, does not double-submit).
* An unknown symbol raises `InvalidSymbolError`.
* Canceling a nonexistent or already-terminal order raises `OrderNotFoundError`.
* `get_trading_rules` returns a `ContractSpec` consistent with `symbol.market_type`.
* Subscribing to funding for a non-perpetual symbol raises `InvalidSymbolError`.
* The order status state machine never allows an illegal transition
  (`Order.transition_to` raises `InvalidOrderTransitionError`).

`tests/test_core_models.py` covers the data models directly (timestamp
round-tripping, `ContractSpec`'s spot/perpetual invariant, the order state
machine). `tests/test_precision_properties.py` uses `hypothesis` to
property-test `PrecisionRule` rounding/validation across many generated
step sizes and values — reuse this pattern (`hypothesis.strategies`) when
your adapter adds its own precision/rounding logic for a specific
exchange's tick/lot size format.

Run the whole suite with:

```bash
pytest tests/ -v
```

All tests must pass before a change is merged. mypy (`mypy .`, configured
`strict = true` in `pyproject.toml`) must also report no errors for new
code added under `core/`, `exchange_interface/`, `storage/`, `risk/`,
`strategy/`, `execution/`, or your new `adapters/<exchange>/` package.

---

## 6. How to add a new exchange adapter — step by step

1. Create `adapters/<exchange>/` (e.g. `adapters/binance/`) alongside
   `exchange_interface/`.
2. Implement `symbols.py`: native-symbol <-> `core.symbol.Symbol` mapping.
3. Implement `auth.py`: your `AuthStrategy` subclass (§3.3).
4. Implement `market_data.py`: your `MarketDataInterface` subclass,
   starting with the `normalize_*` methods and unit-testing them against
   recorded fixtures before wiring up real websockets (§3.5).
5. Implement `trading.py`: your `TradingInterface` subclass, mapping every
   native error path through `errors.py` (§3.2).
6. Write `tests/test_<exchange>_contract.py` mirroring
   `tests/test_mock_adapter_contract.py` (§5), using recorded fixtures or a
   sandbox/testnet endpoint — never real funds/mainnet in automated tests.
7. Run `pytest tests/ -v` and `mypy .`; both must be clean.
8. Do not add exchange SDK dependencies to the shared `pyproject.toml`
   without discussion — prefer `aiohttp`/`httpx` + `websockets`, which are
   already dependencies, so every adapter shares the same transport stack.

---

## 7. Design notes / rationale

* **Timestamps** are canonicalized to UTC epoch-milliseconds
  (`core.timestamp.Timestamp`) at the adapter boundary so no layer above it
  ever has to reason about an exchange's native unit (s/ms/ns) or timezone.
* **Symbols** carry `exchange` and `native_symbol` alongside the
  canonical `base`/`quote`/`market_type`, so the same `Symbol` can be
  round-tripped back to a request without re-deriving the native spelling,
  while still being comparable/hashable across exchanges by its `canonical`
  string.
* **Precision** is modeled as `Decimal` step sizes (not decimal-place
  counts), because that is the lossless representation and matches how
  most exchanges actually express tick/lot size.
* **`ContractSpec`** models spot and perpetual with one dataclass plus an
  optional `PerpetualDetails` block rather than two parallel class
  hierarchies, so generic code ("is this symbol active", "what's the min
  notional") doesn't need an `isinstance` check, while perpetual-only
  fields stay grouped and validated together.
* **Order idempotency** is caller-supplied (`client_order_id`), because
  only the caller (execution layer) knows whether a retry is "the same
  order again" — the adapter's job is just to honor it.

## 测试与CI

### 本地安装（含国内镜像）

```bash
python -m venv .venv && source .venv/bin/activate
# 国内用户可通过环境变量切换 pip 镜像（例如清华源）：
export PIP_INDEX_URL=https://pypi.tuna.tsinghua.edu.cn/simple
pip install -e ".[dev]"      # 运行时依赖 + pytest / pytest-asyncio / hypothesis / pytest-cov / mypy / ruff
# 仅测试依赖：pip install -e ".[test]"
```

要求 Python ≥ 3.11（CI 覆盖 3.11 与 3.12）。

### 运行测试

```bash
scripts/run_tests.sh               # 离线测试（-m "not live"），已安装 pytest-cov 时输出覆盖率
INSTALL=1 scripts/run_tests.sh     # 先执行 pip install -e ".[dev]"（会使用 PIP_INDEX_URL）
LIVE=1 scripts/run_tests.sh        # 同时运行访问真实交易所测试网的 live 测试
scripts/run_tests.sh -k backtest   # 其余参数透传给 pytest
make test / make lint / make typecheck
```

- pytest 配置位于 `pyproject.toml` 的 `[tool.pytest.ini_options]`：`asyncio_mode = "auto"`（`async def` 测试无需显式标记），`testpaths = ["tests"]`，默认 `-m "not live"`。
- 标记：`live` —— 访问真实网络（`tests/conftest.py` 自动为 `test_testnet_connectivity.py` / `test_network_connectivity.py` 打标，默认跳过）；`integration` —— `tests/integration/` 下的离线跨组件测试，默认运行。

### GitHub Actions

`.github/workflows/ci.yml`：`python` job 覆盖 Python 3.11/3.12（`uv sync --extra dev --frozen` 后经 maturin 构建本地 `crypto_quant_core`，`maturin develop` 后跑 `pytest` 含跨语言一致性测试；存量全量 ruff/mypy 非阻塞，P1 新增 Python 文件强制 `mypy --strict`）；`rust-arm64` job 在 `macos-14` 跑 fmt、clippy `-D warnings`、cargo test、cargo audit 与 Python 一致性测试。

## 全自动交易与模拟盘

`execution/auto_trader.py` 是一个全自动交易 runner：按固定周期运行策略 → 计算目标仓位 → 与当前持仓求差 → 风控 → 下单，同时保留完整的人工干预手段。**默认交易所为模拟盘 `paper`**：价格来自币安公开行情（无需 API Key），成交由本地模拟（市价单按买一/卖一价 + 滑点成交并收 taker 手续费；限价单挂单，后续轮询价格穿越时按限价成交并收 maker 手续费），账户（余额、持仓、均价、已实现盈亏、手续费）持久化在 `data/paper/paper_<market>.json`，重启不丢。

### 一次性准备

```bash
cp .env.example .env
# 至少设置：DASHBOARD_API_TOKEN=<随机串>，STRATEGY_EXCHANGE=paper（让看板策略的默认权重指向 paper:BTC/USDT:SPOT 等）
# 可选：FEISHU_WEBHOOK_URL / DINGTALK_WEBHOOK_URL 接收周期汇总与告警
set -a; source .env; set +a
```

三个进程必须使用**同一个 SQLite 文件**（默认 `data/sqlite/app.db`）和同一个模拟盘状态目录（默认 `data/paper`）。

### 三个终端

```bash
# 终端 1：看板（模式切换 / 审批 / 一键平仓 / kill switch / 调参）
STRATEGY_EXCHANGE=paper uvicorn web_dashboard.backend.main:app --host 127.0.0.1 --port 8787

# 终端 2：全自动交易 runner（默认每 300 秒、对齐到 K 线收盘后 5 秒运行一次）
STRATEGY_EXCHANGE=paper AUTO_EXCHANGE=paper AUTO_MARKET=spot AUTO_INTERVAL_SECONDS=300 \
  python -m execution.auto_trader
#   只跑一个周期：python -m execution.auto_trader --once

# 终端 3：对账服务（与 runner 共用同一模拟盘账户与同一数据库）
RECON_EXCHANGE=paper RECON_MARKET=spot RECON_DB_PATH=data/sqlite/app.db \
  python -m execution.reconciliation_service
```

浏览器打开 `http://127.0.0.1:8787/`，在「全自动交易」面板把“看板显示的交易所”切换为 `paper` 即可看到模拟盘持仓与净值（持仓/净值曲线来自对账服务写入的 `account_snapshots`，权益/盈亏摘要来自 runner）。

Docker：`docker compose up dashboard auto_trader reconciliation`（`auto_trader` / `reconciliation` 两个服务已在 `docker-compose.yml` 中配置为 paper + 同一数据库）。

永续模拟盘：把 `AUTO_MARKET=perpetual`、`STRATEGY_MARKET_TYPE=LINEAR_PERPETUAL`、`RECON_MARKET=perpetual` 一起设置（`PAPER_LEVERAGE` 控制杠杆，默认 1）。同一数据库内请只运行一个 paper 市场，否则对账会把现货与永续的本地订单合并比较。

### 每个周期做什么

1. 检查 kill switch（启用 → 本周期 HALTED，不下单）与模式（PAUSED → 不下单）；
2. 从看板同一个 SQLite 配置加载已注册策略及参数（看板里改的参数下一个周期生效）；
3. 拉取实时报价（可选 `AUTO_CANDLE_INTERVAL` 拉取最新收盘 K 线）、当前持仓与余额 → 策略给出目标仓位 → `execution/target_position.py` 求差；低于 `AUTO_MIN_TRADE_NOTIONAL`/最小名义金额/策略 `rebalance_threshold_pct` 的零碎差额跳过；
4. 批量风控预检（看板风控限额）+ 执行器逐单风控（通用风控链 + 看板风控），**每笔下单前再次检查 kill switch 与 PAUSED**；
5. `AUTO` 模式直接经 `SqliteOrderExecutor` 下单，`decision_id = auto:<cycle_id>:<symbol>`，计划先写入 `auto_trader_cycles` 再下单，进程崩溃后重跑同一周期会复用相同订单 ID，不会重复下单；`APPROVAL` 模式只生成待审批计划；
6. 结果写入 SQLite（`auto_trader_cycles`、`config` 中的状态与账户摘要）并通过通知模块（飞书/钉钉等）发送周期汇总（订单、成交、权益、盈亏、错误）。

### 人工干预

| 手段 | 位置 | 效果 |
| --- | --- | --- |
| Kill switch | 看板「风控」/ `POST /api/dashboard/kill_switch` | 每周期及每笔下单前检查，启用即停止下单 |
| 模式 AUTO / APPROVAL / PAUSED | 看板「全自动交易」/ `POST /api/dashboard/auto_trader/mode` | PAUSED 不下单；APPROVAL 生成待审批计划 |
| 审批计划 | `POST .../auto_trader/plan/preview` → `.../plan/approve`（一次性 token）；`.../plan/reject` | 只有批准后才执行；超过 `AUTO_APPROVAL_TTL_SECONDS` 自动过期 |
| 一键平仓 | `POST .../auto_trader/flatten/preview` → `.../flatten/confirm` | 模式置为 PAUSED，runner 撤销挂单并市价平掉全部持仓（仍经风控与 kill switch） |
| 状态 | `GET .../auto_trader/status` | 模式、上个周期、心跳、待审批计划、模拟盘权益/盈亏、最近周期 |

所有接口沿用看板的 `Authorization: Bearer $DASHBOARD_API_TOKEN` 鉴权并写入审计日志。runner 连续 `AUTO_MAX_CONSECUTIVE_ERRORS`（默认 3）个周期出错会自动切到 PAUSED 并发送 CRITICAL 告警；收到 SIGINT/SIGTERM 会先跑完当前周期再退出；同一数据库只允许一个 runner（文件锁 `<db>.auto_trader.lock`）。

### 安全

- 默认 `AUTO_EXCHANGE=paper`。指向真实交易所（binance/bybit/hyperliquid）时，runner 必须显式设置 `AUTO_TRADER_ALLOW_LIVE=true` 才会启动，且仍受各适配器自身“默认测试网 + 主网双重确认”开关约束。
- 默认风控限额较小（单笔 2000、单次合计 10000、单品种 5000），所以 `PAPER_INITIAL_USDT` 默认 3000；加大模拟资金时请同步调高 `dashboard_risk_limits` / `general_risk_limits`，否则订单会被风控拒绝（周期状态 RISK_REJECTED 或订单 REJECTED）。

### 行情数据源说明

- 默认使用 `https://api.binance.com`（现货）/ `https://fapi.binance.com`（U 本位永续）的公开接口 `bookTicker`、`klines`，不需要也不会发送 API Key（复用 `adapters/binance/rest_client.py` + `NullAuth`，需要安装 `aiohttp`）。
- **中国大陆网络可能无法访问 `api.binance.com`**：可设置 `PAPER_PRICE_BASE_URL` / `PAPER_PRICE_FALLBACK_BASE_URLS`（按顺序尝试，默认回退到 `https://data-api.binance.vision`，仅现货公开行情），永续使用 `PAPER_FUTURES_PRICE_BASE_URL`；或通过可访问的代理/镜像地址。行情连续获取失败会让周期报错并在达到阈值后自动暂停。
- 离线演示可用 `PAPER_PRICE_SOURCE=static PAPER_STATIC_PRICES=BTCUSDT=60000,ETHUSDT=3000`。

### 已知限制

- 模拟成交不模拟盘口深度/部分成交/资金费率/强平；永续强平价为近似值（`entry × (1 ∓ 1/杠杆 ± 0.5%)`），仅用于风控规则评估。
- 内置 `TargetWeightStrategy` 只看最新价；runner 会给它一个“按市值折算的现金”视图，使 `现金 + 本品种市值 = 账户总权益`，避免多品种持仓时反复调仓。
- 对账服务与 runner 并发时，若对账恰好发生在下单与本地落库之间的毫秒级窗口内，可能误报一次偏差并触发 kill switch（需人工复核后解除）。
