# quant-hyperliquid

Hyperliquid 公开行情网关（Rust/Tokio）：`POST /info` 公开 REST + 公开 WebSocket，产出经过校验的 `quant_events::MarketEvent`（`OrderBookSnapshot` / `TradeTick` / `FundingEvent` / `ConnectionState`）。

接口事实以 `docs/p2/EXCHANGE_API_VERIFICATION.md` §2 的官方文档核查与 `fixtures/p2/hyperliquid/` 的真实录制为准。

## 范围（public-only）

- **仅公开行情**：不读取任何凭证/密钥/环境变量中的敏感信息，不构造认证头，不访问任何私有或交易类端点，不发送订阅/心跳以外的任何消息。
- 只用两处公开端点：`https://api.hyperliquid.xyz/info`（`meta` / `metaAndAssetCtxs` / `l2Book` / `perpDexs`）与 `wss://api.hyperliquid.xyz/ws`（`l2Book` / `trades` / `activeAssetCtx` 订阅 + `ping`）。
- 仅支持**主 perp dex 的永续合约**（`quote = "USD"`、`market_type = LinearPerpetual`）；spot（`@107`、`PURR/USDC`）一律拒绝。

## 架构

| 模块 | 职责 |
| --- | --- |
| `src/symbols.rs` | `normalize_perp_coin`（`venue=hyperliquid, base=coin, quote=USD, market_type=LinearPerpetual, native_symbol=coin`，保留 `kPEPE`/`xyz:TSLA` 原始大小写）、`is_spot_coin`、`HyperliquidMeta::from_json`（`/info {"type":"meta"}` 的 `universe` 解析、按 coin 查找、按 instrument 反查订阅 coin）、`PerpAssetMeta`（`sz_decimals`、`max_leverage`、`only_isolated`、`is_hip3`、`dex_prefix`） |
| `src/messages.rs` | `parse_ws_message` / `parse_ws_value`（信封 `{"channel","data"}` 分类）、`HyperliquidWsMessage`、`L2BookMessage` / `TradeMessage` / `ActiveAssetCtxMessage` / `AssetCtx`、`MessageContext`（本机 receive/processing/monotonic 捕获 + 可选 exchange_ms）、`l2book_to_snapshot`、`rest_l2book_to_snapshot`、`trade_to_tick`、`active_asset_ctx_to_funding`、`unwrap_recorded_ws_line` |
| `src/rest.rs` | `HyperliquidRestClient`：`/info` POST（无认证、仅 `Content-Type: application/json`），按请求类型向 `TokenBucket` 扣权重（`l2Book=2`，`meta`/`metaAndAssetCtxs`/`perpDexs=20`）；429/418 + `Retry-After` → `bucket.penalize` + `GatewayError::RateLimited`；其他非 2xx → `Transport`（单次请求，不内部无限重试，由调用方退避） |
| `src/gateway.rs` | `HyperliquidConfig`（校验）、`HyperliquidMarketData::{new, run, replay_fixture_dir}`、`GatewayStats`、`ReplayStats`；单连接 `Session`：连接 → 订阅 → 读循环/心跳 → 断线退避重连并重新订阅 |

## 协议细节

### 订阅信封（严格按官方要求）

```json
{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}
{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}
{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}
```

- 每个 coin 依次发送 `l2Book`，再按 `include_trades` / `include_asset_ctx` 追加 `trades` / `activeAssetCtx`。
- 帧由 `format!` 逐字拼出（键顺序 `method` → `type` → `coin` 固定）；coin 在读入时已限制字符集 `[A-Za-z0-9:_.-]`，不可能注入 JSON 语法。
- 服务端以 `channel:"subscriptionResponse"` 回执（回显 `subscription.type`/`coin`）；录制早期因信封写错只收到 `channel:"error"`，因此信封外壳是硬约束。

### `l2Book`：全量快照替换（无增量链）

- 每条 `l2Book` 都是完整订单簿快照（每侧最多 20 档，无序列号、无 diff）。`l2book_to_snapshot` 将 `levels[0]`（bids）按价格严格降序、`levels[1]`（asks）严格升序排序，零数量档位剔除，负数量/非正价格/重复价 → `Protocol` 错误；`sequence = None`，`is_snapshot = true`。
- 网关对每个 coin 持有 `L2OrderBook::with_policy(symbol, SequencePolicy::HyperliquidSnapshotOnly)`，每条 `l2Book` 直接 `apply_snapshot`（整体替换），再发布 `MarketEvent::OrderBookSnapshot`；不等待 delta、不发 `GapEvent`，`GatewayStats::gaps` 恒为 0。
- 该策略下 `L2OrderBook::apply_delta` 返回 `ApplyOutcome::RequiresSnapshot`；`is_usable()` 只要求非空双边簿。
- `time` 字段：官方 WS 文档未写明单位；REST 示例、实录与 `[推断]` 均为 13 位毫秒 epoch。实现按**毫秒**处理（`TimestampNs::from_epoch_ms` → `exchange_ts_ns`），其余时基本机捕获。**该假设待官方文档进一步确认。**

### `trades`：`data` 是数组

`{"channel":"trades","data":[{...}, {...}]}`，一帧可含多笔；每笔产出独立 `TradeTick`。`side` 是**主动方**：`"B"`（Bid）→ `TickSide::Buy`，`"A"`（Ask）→ `TickSide::Sell`，其他取值一律 `Protocol` 错误（不猜）。`trade_id = tid.to_string()`（50-bit hash；全局唯一需 `(block_time, coin, tid)`，当前事件 schema 只用 `tid`）。

### `activeAssetCtx`：预测资金费率

`{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{...}}}` → `FundingEvent`：

- `funding_rate = decimal(ctx.funding)`（当前预测费率，非已结算）；`is_settled = false`；`next_funding_time = None`。
- 该频道无逐条时间戳：`timestamp = MessageContext::capture_now()`（`exchange_ts_ns = None`，本机时钟）。
- ctx 字段容错：WS ctx 与 REST `metaAndAssetCtxs` 字段集不同（WS 官方类型不含 `premium`/`impactPxs`/`dayBaseVlm`，且 `premium`/`midPx`/`impactPxs` 可为 `null`），`AssetCtx` 数值字段全部为 `Option<String>`（缺失或 `null` → `None`），`impact_pxs` 缺失/`null` → 空 `Vec`；只有转换时真正需要的字段（`funding`）缺失或不是十进制字符串才返回 `Protocol` 错误，不 panic。

### 心跳、pong 与重连

- 连接建立后按 `gateway.heartbeat.ping_interval_ms` 发送 `{"method":"ping"}`；服务端回 `{"channel":"pong"}`。官方：服务端 60 秒未向客户端发送消息即断连，默认 `ping_interval_ms = 15s` 足够小。
- 监控用 `ConnectionMonitor`：`on_connected` / `on_message`（任意入站帧，含 pong）/ `on_ping_sent` / `on_pong` / `evaluate`（静默 ≥ `stale_after_ms/2` → `Degraded`，≥ `stale_after_ms` → `Stale`）/ `should_ping` / `heartbeat_error`（pong 超时 `pong_timeout_ms` 或静默超 `stale_after_ms`）。
- pong 超时/静默/读错误/对端关闭 → 结束当前连接并发布 `Disconnected(reason)`，按 `ExponentialBackoff`（`GatewayConfig::reconnect`）退避，发布 `Reconnecting`，重新连接并**重新发送全部订阅**。连接成功并收到 `subscriptionResponse` 或首条数据后 `backoff.reset()`。
- 重连预算耗尽（`reconnect.max_attempts` 用尽）时记录 warn 并返回 `Ok(GatewayStats)`；`shutdown` 变为 `true` 时发布 `Disconnected(reason="shutdown")` 并退出。
- 协议层 Ping 帧自动回 Pong；pong 文本帧（`channel:"pong"`）同时计入 `on_pong` 与 `on_message`。

### `error` 频道与容错

- 官方订阅文档未列出 `channel:"error"`（未文档化，但实录早期确实出现：订阅信封错误时返回 `{"channel":"error","data":"..."}`）。网关收到后 `errors += 1` + warn，并按核查文档 R10 视为订阅被拒：结束当前连接、按退避重连并重新发送全部订阅，避免某个订阅静默死亡而连接仍显示健康。
- 其余不致命异常同样只计数 + warn，不崩溃：非法 JSON/协议错误（parse error）、未知 channel、未订阅 coin 的 `l2Book`/`trades`/`activeAssetCtx`、coin 与 instrument 不匹配、非法数值。
- 发布路径只用 `EventPublisher::try_publish`（有界队列），不 `await` 队列；`PublishError::Full/Closed` → `queue_drops += 1` + warn，读循环继续（`l2Book` 每条都是全量快照，丢一条可被下一条自然替换）。

## 事件映射表

| 来源 | 条件 | 事件 | 关键字段 |
| --- | --- | --- | --- |
| `l2Book`（WS）或 `/info type=l2Book`（REST 基线，非致命） | `coin` 已订阅 | `MarketEvent::OrderBookSnapshot` | bids 降序 / asks 升序、零量档剔除、`sequence=None`、`is_snapshot=true`、`exchange_ts_ns = time_ms` |
| `trades[].side = "B"` | coin 已订阅 | `MarketEvent::TradeTick` | `side=Buy`、`trade_id=tid`、`exchange_ts_ns = time_ms` |
| `trades[].side = "A"` | coin 已订阅 | `MarketEvent::TradeTick` | `side=Sell`、`trade_id=tid` |
| `trades[].side` 其他值 | — | 无事件 | `Protocol` 错误 → `errors += 1` + warn |
| `activeAssetCtx` | coin 已订阅且 `ctx.funding` 可解析 | `MarketEvent::FundingEvent` | `funding_rate=ctx.funding`、`is_settled=false`、`next_funding_time=None`、`exchange_ts_ns=None` |
| 连接建立 / 断开 / 重连中 / 失去活性 | — | `MarketEvent::ConnectionState` | `symbol=None`、`reason`（如 `"shutdown"`、错误文本、静默毫秒数） |
| `subscriptionResponse` / `pong` | — | 无事件 | 仅更新监控/日志（pong 同时清 pong 超时） |
| `error`（订阅被拒） | — | 无事件 | `errors += 1` + warn，结束连接并按退避重连重订阅 |
| 未知 channel / 解析失败 | — | 无事件 | `errors += 1` + warn，不中断连接 |

所有事件发布前都执行 `MarketEvent::validate()`；时间戳只用 `TimestampNs::from_epoch_ms` 升位与 `EventTimestamps` 捕获，四时基不混用；价格/数量只用 `quant_core::decimal_from_str` 精确十进制解析（无浮点）。

## 配置

```rust
pub struct HyperliquidConfig {
    pub rest_url: String,   // 默认 "https://api.hyperliquid.xyz/info"
    pub ws_url: String,     // 默认 "wss://api.hyperliquid.xyz/ws"
    pub coins: Vec<String>, // 默认 ["BTC"]；非空、不重复、每个都通过 normalize_perp_coin
    pub gateway: GatewayConfig, // 默认 rest_rate_limit = RateLimitConfig::hyperliquid_default() (1200 weight/min)
    pub include_trades: bool,     // 默认 true
    pub include_asset_ctx: bool,  // 默认 true
}
```

`HyperliquidConfig::validate()`（`new()` 也会调用）拒绝：空/重复/spot/含空白或非法字符的 coin、非法 URL 或错误 scheme（REST 仅 `http`/`https`，WS 仅 `ws`/`wss`，必须有 host）、以及任何非法的 `GatewayConfig`（如 `queue.capacity=0`、`ping_interval_ms >= stale_after_ms`、`heartbeat`/`reconnect`/`rest_rate_limit`/`read_timeout_ms` 为 0、`max_attempts=Some(0)`）。

`HyperliquidMarketData::run(&self, publisher, shutdown)` 流程：可选 REST `l2Book` 基线（每个 coin 一次；失败仅 warn，不致命）→ 连接 → 订阅 → 读循环（`tokio::select!`：`shutdown.changed()` / `ws.next()` / 心跳 tick）→ 断线退避重连。

`GatewayStats`：

| 字段 | 含义 |
| --- | --- |
| `connects` | 成功建立并发出订阅的 WS 连接数 |
| `disconnects` | 已建立连接的结束次数（含 shutdown） |
| `snapshots` | 已应用并入队的 `l2Book` 快照数（含 REST 基线） |
| `trades` | 已转换并入队的 `TradeTick` 数 |
| `funding_updates` | 已转换并入队的 `FundingEvent` 数 |
| `gaps` | 恒为 0（快照制无缺口概念） |
| `errors` | error 帧、解析/转换失败、未订阅 coin、非法事件、无法入队的事件数 |
| `reconnects` | 断线后发起的重连尝试次数（发布 `Reconnecting` 时 +1） |
| `pings_sent` | 发送的 `{"method":"ping"}` 数 |
| `queue_drops` | 有界队列满/关闭导致的丢弃数 |
| `events_published` | 被 publisher 接受的事件数（行情 + 连接状态） |

`ReplayStats { events, snapshots, trades, funding, errors }`（`events` 成功入队数；`errors` 含 error 帧、未知 channel、解析/转换失败与无法入队的事件）。

`HyperliquidMarketData::replay_fixture_dir(dir, publisher)`（同步）读取目录下所有 `rest_l2book_*.json`（作为基线快照）与 `ws_*.jsonl`（逐行：录制器信封 `{"recv_ts_ns","msg"}` 由 `unwrap_recorded_ws_line` 拆出原始帧，再走与在线路径相同的解析/转换器；`error` / 未知 channel 计入 `errors` 并跳过）。`publisher` 非阻塞使用，队列满时丢弃的事件计入 `errors`。

## 限速与权重（官方已核实）

来源：`docs/p2/EXCHANGE_API_VERIFICATION.md` §2.6。

- REST：`/info` 共享 1200 weight/min/IP。`l2Book`（及 `allMids` 等）权重 **2**；`meta`、`metaAndAssetCtxs`、`perpDexs`、`allPerpMetas` 等其余已文档化请求权重 **20**。`HyperliquidRestClient` 按请求类型扣权重：`INFO_WEIGHT_L2_BOOK = 2`、`INFO_WEIGHT_META = 20`；调用方应缓存 `meta`，不要每轮询都拉取。
- WS 上限：每 IP ≤ 10 连接、≤ 30 新建连接/分钟、≤ 1000 订阅、≤ 2000 出站消息/分钟（ping 计入）；客户端 ping 间隔默认 15s 远低于配额；断线必须退避（`ExponentialBackoff`，不会立即无限重连）。
- 429/418 处理：读取 `Retry-After`（秒，缺省按 1000ms）→ `bucket.penalize` → 返回 `GatewayError::RateLimited { retry_after_ms }`；下一次 `acquire` 会等到惩罚窗口结束。5xx → `Transport` 错误且不惩罚桶，由调用方退避重试。
- 待核实/风险：官方未给 429 响应体格式（按通用 HTTP 处理）；若返回其它限速信号（如 200 但带限速提示）目前无法识别。

## HIP-3（builder-deployed perps）预研与 TODO

官方已核实（`docs/p2/EXCHANGE_API_VERIFICATION.md` §2.7）：

- builder perp 命名固定为 `{dex}:{coin}`（例：`test:ABC`、`xyz:TSLA`）；asset id = `100000 + perp_dex_index * 10000 + index_in_meta`。
- `POST /info {"type":"perpDexs"}` 返回 `[null, {name, fullName, deployer, ...}]`（首元素 `null` 代表主 dex）；`meta` / `metaAndAssetCtxs` 支持可选 `dex` 参数（缺省空串 = 第一个/主 perp dex）；`allPerpMetas` 返回所有 dex 的 meta。各 dex 有独立保证金、订单簿与抵押品（任意 quote asset，主 dex 为 USDC）。

本 crate 当前实现（保守，仅识别）：

- `PerpAssetMeta.is_hip3 = name.contains(':')`；`PerpAssetMeta.dex_prefix = Some(dex)`（`name = "{dex}:{coin}"`）。`normalize_perp_coin` 接受 `{dex}:{coin}` 形式并原样保留（校验恰好一个 `:`、前后非空、字符集受限）。
- `HyperliquidRestClient::perp_dexs()` 仅作只读发现，可用于外部自行筛选 / 查询其他 dex；`meta()` / `meta_and_asset_ctxs()` / `l2_book()` 目前**只访问主 dex**（不带 `dex` 参数）。
- **不对 HIP-3 做特殊订阅或解析**：若把 `xyz:TSLA` 放入 `coins`，网关会原样用 `coin: "xyz:TSLA"` 发送 `l2Book`/`trades`/`activeAssetCtx` 订阅并解析响应；HIP-3 的 WS `coin` 写法官方未核实（`[未核实]`，见 TODO 文档 P2-TODO-08），默认建议仅用主 dex 币种。
- 待核实：HIP-3 `metaAndAssetCtxs` 是否带 `dex` 字段、其 `activeAssetCtx` 的 ctx 是否与主 dex 同构、`perpDexs` 下标与 `perp_dex_index` 是否严格对应、非 USDC 抵押时的计价单位。主 dex 永续统一使用 `quote="USD"`；HIP-3 若接入需重新评估 quote 语义。

其它 TODO：

- `l2Book.time` / `trades[].time` 的毫秒单位是官方文档未明示的推断（REST/实录均 13 位 ms）。
- `onlyIsolated` 官方已标 deprecated（优先语义为 `marginMode`）；当前仅按 `Option<bool>` 解析 `onlyIsolated`，`marginMode` 未映射，`isDelisted` 未过滤（由调用方决定）。
- `tid` 不是全局唯一成交 id（需 `(block_time, coin, tid)`）；当前 `TradeTick.trade_id` 仅 `tid`。

## 测试与 bench

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd /Users/wen/Code/crypto_quant_framework

cargo fmt --manifest-path rust/Cargo.toml -p quant-hyperliquid
cargo clippy --manifest-path rust/Cargo.toml -p quant-hyperliquid --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml -p quant-hyperliquid
cargo bench --manifest-path rust/Cargo.toml -p quant-hyperliquid --no-run
cargo bench --manifest-path rust/Cargo.toml -p quant-hyperliquid   # 可选：小样本实测
```

测试分布（`cargo test -p quant-hyperliquid`，全部无 `ignore`、不访问外网）：

- `tests/fixtures.rs`：真实录制回放与解析——`rest_meta.json`（235 universe、BTC/ETH、反查往返）、`rest_l2book_BTC.json`（20/20、有序不交叉、与录制逐档一致）、`rest_meta_and_asset_ctxs.json`（`[meta, ctxs]` 对齐、全部 ctx 价格可解析）、`ws_l2book_trades_ctx.jsonl`（按 channel 分类、全部 `l2Book` → 有序 `OrderBookSnapshot`、全部 `trades` → `TradeTick` 且 side ∈ {Buy,Sell}、全部 `activeAssetCtx` → `FundingEvent(is_settled=false)`）、`replay_fixture_dir`（事件计数/顺序/基线替换/队列满计入 errors/缺失目录报错）。
- `tests/symbols.rs`：符号规范化（`BTC`、`kPEPE`、`xyz:TSLA` 保留；`@107`、`PURR/USDC`、空白/控制字符/非法字符拒绝）、`is_spot_coin`、`HyperliquidMeta` 解析/反查/非法负载拒绝。
- `tests/config.rs`：默认配置与 16 种非法配置拒绝（空/重复/spot coin、非法 URL/scheme、gateway 子配置非法）。
- `tests/messages.rs`：合成帧测试（协议违规 → `Protocol`、零量档剔除与排序、side 不猜测、activeAssetCtx 可选/可空字段容错、trades 数组）。
- `tests/gateway_ws.rs`（`MockWsServer` 端到端）：订阅信封逐字校验、全量替换（第二条快照不含第一条档位）、trades 两侧、FundingEvent、连接状态与统计；`include_*` 开关；pong 超时重连（`connects >= 2`、`pings_sent >= 1`）；正常 pong 保持连接不重连；服务端 close 后重连并重新发送完整订阅；`error` 帧触发重连重订阅，坏帧/未知 channel/未订阅 coin 只计数不崩溃且后续快照正常发布；队列满不阻塞读循环（`queue_drops` 计数）。
- `tests/rest.rs`（`MockHttpServer`）：`meta` / `meta_and_asset_ctxs` / `l2_book` 解析与请求体校验、按类型扣权重（2/20）、429 + `Retry-After: 1` → `RateLimited{retry_after_ms:1000}` 且桶被惩罚、重试等待、418 缺省惩罚、5xx → `Transport` 不惩罚、URL 校验与缺省端点。

Bench（Criterion，`sample_size(20)`，小样本快速跑）：

- `parse_l2book_ws`：录制 fixture 的真实 `l2Book` 帧文本 → `parse_ws_message` → `l2book_to_snapshot`（含排序与校验）。
- `apply_snapshot_replacement`：对 `L2OrderBook`（`HyperliquidSnapshotOnly`）反复 `apply_snapshot` 全量替换录制快照。
