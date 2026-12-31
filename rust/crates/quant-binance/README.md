# quant-binance

Binance USD-M 永续合约的**公开行情**网关 crate（P2 阶段）。只使用公开 REST 与公开 WebSocket 行情流：没有 API Key、没有签名、没有 listenKey、没有下单端点，源码中不读取任何环境变量凭据（`apps/market-gateway/tests/public_only_audit.rs` 会静态扫描 `src/`）。

## 范围

| 能力 | 实现 |
| --- | --- |
| 交易对元数据 | `GET /fapi/v1/exchangeInfo` → `SymbolIndex`（仅 `contractType=PERPETUAL` 且 `status=TRADING`；解析 `PRICE_FILTER.tickSize`、`LOT_SIZE.stepSize`、`MIN_NOTIONAL.notional`） |
| 深度快照 | `GET /fapi/v1/depth?symbol=..&limit=1000` → `OrderBookSnapshot` |
| 资金费率参考 | `GET /fapi/v1/premiumIndex?symbol=..`（原始 JSON） |
| 增量深度 | WS `btcusdt@depth@100ms`（Public 路由）→ `OrderBookDelta` / `OrderBookSnapshot` |
| 逐笔成交 | WS `btcusdt@aggTrade`（Market 路由）→ `TradeTick`；解析器同时兼容 `@trade` 载荷 |
| 标记价格/预测资金费 | WS `btcusdt@markPrice@1s`（Market 路由）→ `FundingEvent` |
| 最优挂单 | WS `btcusdt@bookTicker`：可解码为 `BookTickerEvent`，但**不映射** `MarketEvent`（见映射表） |

不在范围内：账户/订单/仓位、`userDataStream`、`openInterest`、`ticker/24hr`、独立 `fundingRate` 端点、REST 快照分页。

## 模块结构

```
src/
  symbols.rs   SymbolIndex：exchangeInfo → 规范 InstrumentId + 过滤参数
  messages.rs  WS/REST 载荷解析；四时基 MessageContext；depth_to_delta / trade_to_tick /
               funding_event_from_mark_price / depth_snapshot_from_rest
  rest.rs      BinanceRestClient：权重、429/418（Retry-After）与 TokenBucket 同步
  sync.rs      DepthSynchronizer：Buffering → Synced ⇄ ResyncRequired 状态机（封装 quant-orderbook 的 L2OrderBook）
  gateway.rs   BinanceUsdmConfig / BinanceMarketData::run（双连接、重连、心跳、快照调度、发布）
               BinanceMarketData::replay_fixture_dir（离线回放录制的 fixtures）
```

共享层依赖：`quant-core`（InstrumentId、Price/Quantity、TimestampNs、decimal_from_str）、`quant-events`（MarketEvent 及各事件、validate）、`quant-orderbook`（`L2OrderBook` + `SequencePolicy::BinanceUsdm`）、`quant-gateway`（`EventPublisher`、`TokenBucket`、`ConnectionMonitor`、`ExponentialBackoff`、`GatewayConfig/Error`、`testkit`）。

## WebSocket 路由（2026-12-31 核实）

Binance 自 2026-04-23 起把 USD-M 行情流拆到两个路由（详见 `docs/p2/EXCHANGE_API_VERIFICATION.md`）：

- **Public**：`wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms/btcusdt@bookTicker` —— `depthUpdate`、`bookTicker`。
- **Market**：`wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s` —— `aggTrade`、`markPriceUpdate`。
- 无路由的旧 `/stream` 只推 Public 流，已不再使用；官方 USD-M 没有 `@trade` 流（解析器保留 `trade` 支持仅作兼容/历史 fixture）。

`BinanceMarketData::run` 同时维护两条连接（各自重连、各自 `ConnectionMonitor`）：深度同步只在 public 连接；`include_trades`/`include_mark_price` 控制是否建立 market 连接。

`BinanceUsdmConfig::public_stream_url()` 生成 Public 路由 URL，`combined_stream_url()` 是它的别名；`market_stream_url()` 返回 `Option<String>`（两个开关都为 false 时为 `None`）。`ws_public_url` / `ws_market_url` 可整体覆盖 URL（测试、代理用）。

## 同步与缺口恢复（USD-M 官方流程）

参考 Binance 官方 *How to manage a local order book correctly*（USD-M Futures 版）与 `docs/p2/EXCHANGE_API_VERIFICATION.md`：

1. 连接 public 流，收到首个 `depthUpdate` 后发起 `GET /fapi/v1/depth?symbol=..&limit=1000`，同时把到达的增量放入**有界**缓冲（`gateway.max_buffered_deltas`，溢出则清空缓冲、保留最新一条并进入 `ResyncRequired`）。
2. 缓冲期间不对外输出 book 事件；本地 `L2OrderBook` 不可用。
3. 快照到达后：
   - 丢弃缓冲中所有 `u <= lastUpdateId` 的事件；
   - 首个保留事件必须满足官方规则 `U <= lastUpdateId + 1 <= u`（实现依赖的 `quant-orderbook` 策略接受 `U <= lastUpdateId + 1`，且首事件允许 `U <= lastUpdateId` 的重叠，此时 `pu` 可指向基线之前；官方文档写 `U <= lastUpdateId <= u`，比实现更保守，两者兼容）；
   - 之后每个事件必须 `pu == 上一已应用 u`（USD-M 的连续性由 `pu` 链决定；`U` 可以远大于 `last + 1`，因为两次推送之间的中间更新不会单独发布）；否则为缺口。
4. 成功：发布 `OrderBookSnapshot(sequence=lastUpdateId)`，随后按顺序发布追赶期间应用的每条 `OrderBookDelta`，状态变为 `Synced`。
5. 实时阶段：`Synced` 后每条事件交给 `L2OrderBook::apply_delta`：
   - `Applied` → 发布 `OrderBookDelta`；
   - `u <= last` → 静默丢弃（`Stale`）；
   - `pu != last`（或 `U <= last` 的非首条重叠）→ `Gap`。
6. **Gap 处理**：发布 `MarketEvent::Gap`（`expected_sequence`=最后已应用 `u`，`received_sequence`=违规事件的 `pu`，`missing_count`=两者差值；`detected_at` 为 UTC 纳秒），作废本地 book，按 `gateway.resnapshot_cooldown_ms` 冷却后重新拉取快照；恢复后发布新的 `OrderBookSnapshot` 及其后追加的 delta。
7. **队列满**：`EventPublisher::try_publish` 返回 `Full/Closed` 时计入 `queue_drops` 并 `warn!`，不阻塞读循环。若被丢的是 delta（或追赶期间的快照/缓冲 delta），同步器被 `mark_resync`，冷却后重拉快照；其他事件只计数。
8. **重连**：每次连接重建会话（新的 `DepthSynchronizer`），因此重连后总是先缓冲、拉新快照再重建 book。外层使用 `ExponentialBackoff`（`gateway.reconnect`），成功完成连接（TCP/WS 握手成功）后 `reset()`；`shutdown` 时发布 `Disconnected(reason="shutdown")`。
9. **REST 限速**：`BinanceRestClient` 用 `TokenBucket` 在请求前按权重 `acquire`；HTTP 429/418 时读 `Retry-After`（整数或小数的秒数，经 `parse_retry_after_ms` 换算为毫秒；缺失或不可解析时按默认 1000 ms 惩罚 `bucket.penalize`），返回 `GatewayError::RateLimited { retry_after_ms }`，网关等待 `max(retry_after_ms, 1)` 后重试（该路径不计入普通重试预算）；200 响应读 `X-MBX-USED-WEIGHT-1M` 并 `sync_used_weight` 校准桶。5xx → `Transport`，4xx → `Protocol`，按指数退避重试并受 `ReconnectConfig::max_attempts` 约束。
10. **心跳/陈旧检测**：网关按 `min(ping_interval_ms, stale_after_ms/4)` 的节拍驱动 `ConnectionMonitor::evaluate` 与 `heartbeat_error`；收到 Ping 帧回 Pong；`evaluate` 报 `Stale/Degraded` 时发布对应 `ConnectionState`；`heartbeat_error` 超过 `stale_after_ms` 后主动断开并 `Reconnecting`。
11. **时间**：`MessageContext` 捕获本地 `receive_ts_ns`、`processing_ts_ns`（UTC ns）与 `monotonic_ns`；交易所时间 `exchange_ts_ns` 由事件毫秒字段 `E`（成交用 `T`，REST 快照用 `E`）精确放大 1e6 倍得到，三类时间基不混用。

## 配置项（`BinanceUsdmConfig`）

| 字段 | 默认 | 说明 |
| --- | --- | --- |
| `rest_base_url` | `https://fapi.binance.com` | 仅 http(s)://；校验 host |
| `ws_url` | `wss://fstream.binance.com` | ws(s)://；不含 `?`/`#`；路由路径自动拼接 |
| `ws_public_url` | `None` | 覆盖 public 路由完整 URL（测试/代理） |
| `ws_market_url` | `None` | 覆盖 market 路由完整 URL |
| `symbols` | `["BTCUSDT"]` | 非空、ASCII 字母数字、不重复（大小写不敏感去重） |
| `gateway` | `GatewayConfig::default()` | 队列容量（默认 4096）、重连、心跳、REST 令牌桶、`max_message_bytes`、`max_buffered_deltas`、`resnapshot_cooldown_ms`（默认 1000）、`read_timeout_ms` |
| `depth_speed` | `"100ms"` | 允许 `"100ms" | "250ms" | "500ms"` |
| `include_trades` | `true` | 订阅 `@aggTrade`（market 连接） |
| `include_mark_price` | `true` | 订阅 `@markPrice@1s`（market 连接） |

`validate()` 校验以上全部约束并透传 `GatewayConfig::validate()`；`BinanceMarketData::new(config)` 会调用它。`run` 启动时还会用 `SymbolIndex` 校验每个 `symbol` 是 `TRADING` 永续，否则 `GatewayError::Config`。

`GatewayStats`（`run` 返回）：`connects, disconnects, snapshots, deltas_applied, trades, gaps, resyncs, queue_drops, events_published, funding_events, protocol_errors`。
`ReplayStats`（`replay_fixture_dir` 返回）：`events, snapshots, deltas, trades, gaps, funding, book_tickers, resyncs, queue_drops, protocol_errors`。

## 事件映射

| 来源 | 解析为 | 发布的 `MarketEvent` | 备注 |
| --- | --- | --- | --- |
| WS `depthUpdate`（public） | `DepthUpdateEvent` | 同步中：`OrderBookSnapshot` + 追赶的 `OrderBookDelta`；已同步：`OrderBookDelta` | 零数量为合法删除档位；价格必须 > 0 |
| REST `/fapi/v1/depth` | `OrderBookSnapshot` | 仅在 `on_snapshot` 成功后以 `Synced.snapshot` 发布 | bids 降序、asks 升序；`sequence=lastUpdateId` |
| WS `aggTrade`（或兼容的 `trade`） | `TradePayload` | `TradeTick` | `m=true`=买方是 maker ⇒ 主动方卖出 → `TickSide::Sell`；`m=false` → `TickSide::Buy`；交易所时间用 `T`（缺失回落 `E`）；`trade_id` 为 `a`（trade 为 `t`） |
| WS `markPriceUpdate` | `MarkPriceEvent` | `FundingEvent { funding_rate: r, is_settled: false, next_funding_time: T→ns }` | `is_settled` 恒为 `false`（预测费率）；缺 `r` 视为协议错误 |
| WS `bookTicker` | `BookTickerEvent` | 无 | 解码但不映射；不参与同步 |
| 连接状态 | `ConnectionStateEvent` | `ConnectionState`（`Connected/Disconnected/Reconnecting/Degraded/Stale`） | `reason` 说明断开原因；`shutdown` 时 `Disconnected(reason="shutdown")` |
| 序列缺口 | `GapEvent` | `Gap` | `action=InvalidateBookAndSuspendSignals`；见同步第 6 步 |

所有事件在发布前都经过 `MarketEvent::validate()`；校验失败计入 `protocol_errors` 并丢弃（不 panic）。

## 离线回放

`BinanceMarketData::replay_fixture_dir(fixture_dir, &publisher) -> Result<ReplayStats>` 读取 `fixtures/p2/binance_usdm/` 下的：

- `rest_exchange_info.json`、`rest_depth_<SYMBOL>.json`（配置里每个 symbol 一份）；
- `ws_stream.jsonl`：每行 `{"recv_ts_ns", "source", "msg"}` 或直接是原始 WS 消息；`msg` 可为 combined `{"stream","data"}` 或 raw。回放按 `recv_ts_ns` 构造 `MessageContext`，按录制顺序处理 depth/aggTrade/markPrice，`bookTicker` 仅计数。

`rest_depth_*.json` 是录制中途抓取、与 `ws_stream.jsonl` 对齐的快照。

## 已知限制与 TODO

- **未核实项**以 `docs/p2/EXCHANGE_API_VERIFICATION.md` 为准：USD-M 是否返回 `Retry-After`（Spot 明确、USD-M 文档未写，本实现有则遵守、无则退避）；429/418 的 IP 封禁时长语义；`X-MBX-USED-WEIGHT-1M` 以实际响应头校准。详见该文档“未核实项/保守假设”。
- `bookTicker` 暂无 `MarketEvent` 对应类型，未做 BBO 发布；如需可用 `BookTickerEvent` 新增事件。
- `premium_index` 只实现了带 `symbol` 的查询（weight 1）；不带 symbol（weight 10）与 `openInterest`、`ticker/24hr`、独立 `fundingRate` 端点未实现。
- 同一连接的流数量未在客户端强制（官方上限 1024 流/连接、入站 10 msg/s、24h 强制断开）；网关依赖服务端断开后的重连逻辑。
- 重连后总是重新拉快照（不复用旧 book），因为 `PublicSession` 按连接重建；如频繁断线会增加 REST 权重消耗。
- 队列满导致的丢 delta 会触发整本书 resync（保守策略）。
- `GapEvent` 的 `expected_sequence`/`received_sequence` 采用 `quant-orderbook` 的 `pu` 链语义（`expected`=最后已应用 `u`，`received`=违规 `pu`）；与“`expected=last+1`, `received=U`”的另一种表示不同，下游应按 `Gap` 事件语义处理（作废 book、等待新快照）。
- 仅支持 linear USDT-M 永续；币本位（`dapi`）与交割合约不支持。
- `replay_fixture_dir` 只用于 BTCUSDT 类单 symbol 录制与离线回归，不校验录制时间连续性。

## 测试与基准

```bash
# 全量测试（单元 + fixtures 回放 + 同步状态机 + mock WS/HTTP 端到端 + 解析/配置）
cargo test --manifest-path rust/Cargo.toml -p quant-binance

# 格式与 lint
cargo fmt --manifest-path rust/Cargo.toml -p quant-binance -- --check
cargo clippy --manifest-path rust/Cargo.toml -p quant-binance --all-targets -- -D warnings

# 基准（Criterion，sample_size(20)，真实 fixture）
cargo bench --manifest-path rust/Cargo.toml -p quant-binance --no-run
cargo bench --manifest-path rust/Cargo.toml -p quant-binance
```

基准包含 `binance/parse_depth_update`（回放录制深度帧：`parse_ws_message` → `depth_to_delta`）与 `binance/apply_synced_delta`（重建对齐快照后按 `pu` 链应用已同步的 delta）。Criterion 的测量数值不写入仓库。

测试覆盖：

- `tests/fixture_replay.rs`：真实录制数据（对齐快照、`U <= lastUpdateId+1 <= u`、`pu` 链、零丢弃/零 Gap 同步、逐条与批量应用一致、陈旧快照拒绝与恢复、`replay_fixture_dir` 下游可重建、事件计数与成交/资金费 oracle 对照、四时基分离）。
- `tests/sync_state_machine.rs`：缓冲→同步→实时应用/Stale/Gap、首事件规则、`pu` 不匹配、缓冲溢出/零容量、追赶中缺口、`mark_resync`、无序号/过旧快照、错误 symbol/非法输入。
- `tests/mock_gateway.rs`：Mock WS + Mock HTTP 端到端（同步+缺口+重拉快照、服务端关闭后重连重建 book、429 `Retry-After` 后恢复、静默服务端心跳超时重连、market 路由成交/资金费、队列满丢 delta 强制 resync、已请求 shutdown 立即返回）。
- `tests/parse_and_config.rs`：默认配置、`validate()` 各错误分支、路由 URL 构造、畸形载荷→`Protocol`（不 panic）、depth/delta/snapshot 校验、aggTrade/trade `m` 语义、markPrice→FundingEvent、`MessageContext` 四时基、REST 权重表与客户端参数校验。
