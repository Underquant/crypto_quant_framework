# P2 交易所公开行情接口官方文档核查记录（Binance USD-M Futures / Hyperliquid）

> **基线声明**：本文所有结论基于 **2026-12-31** 访问的官方文档（URL 逐条列出）。交易所文档与接口会变更，**实现上线前与任何字段/权重争议时必须重查**。
> 范围：仅公开只读行情（REST + 公开 WebSocket），不涉及 API Key、签名、下单。
> 证据分级：`[官方]` = 官方文档原文；`[实录]` = 仓内 `fixtures/p2/` 于 2026-12-31 录制的真实响应/消息；`[推断]` = 无官方明文，仅由示例/实录归纳，必须按第 4 节保守处理。
> 说明：developers.binance.com 的指南页以 `.md` 可读；API Reference 目录页经渲染后可读（`curl` 直取会命中 WAF 挑战，故以渲染结果为准）。

---

## 1. Binance USD-M Futures

### 1.1 `GET /fapi/v1/exchangeInfo`
- 官方 URL：`https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data`（Exchange Information），2026-12-31 访问。
- 原文摘录：`"Current exchange trading rules and symbol information"`；Request Weight：`IP Weight 1`；无查询参数。
- 顶层字段（schema）：`timezone`（示例 `UTC`）、`serverTime`（原文 `"Ignore please. If you want to check current server time, please check via "GET /fapi/v1/time""`）、`rateLimits[]`（`rateLimitType/interval/intervalNum/limit`）、`exchangeFilters`、`assets[]`（`asset/marginAvailable/autoAssetExchange`）、`symbols[]`。
  `[实录]` `rest_exchange_info.json` 顶层另有 `futuresType: "U_MARGINED"`（schema 未列，实现须容忍未知顶层字段）。983 个 symbol：`PERPETUAL` 705、`TRADIFI_PERPETUAL` 274、`CURRENT_QUARTER` 2、`NEXT_QUARTER` 2；`status`：`TRADING` 837、`SETTLING` 145、`PENDING_TRADING` 1。
- `symbols[]` 字段（原文）：`symbol`、`pair`、`contractType`（`PERPETUAL`）、`deliveryDate`、`onboardDate`、`status`（`TRADING`）、`baseAsset`、`quoteAsset`、`marginAsset`、`pricePrecision`（原文 **`"please do not use it as tickSize"`**）、`quantityPrecision`（原文 **`"please do not use it as stepSize"`**）、`baseAssetPrecision`、`quotePrecision`、`underlyingType`（`COIN`）、`underlyingSubType[]`、`settlePlan`、`triggerProtect`、`liquidationFee`、`marketTakeBound`、`orderTypes[]`、`timeInForce[]`、`filters[]`。
- `filters[]` 语义（官方 common-definition，`https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/common-definition`，2026-12-31）：
  - `PRICE_FILTER`：`minPrice`/`maxPrice` 为允许的最小/最大价格，`tickSize` 为价格增减步长；任一为 0 即禁用该规则；通过条件 `price >= minPrice`、`price <= maxPrice`、`(price - minPrice) % tickSize == 0`。
  - `LOT_SIZE`：`minQty`/`maxQty`/`stepSize`，条件 `quantity >= minQty`、`quantity <= maxQty`、`(quantity - minQty) % stepSize == 0`。另有 `MARKET_LOT_SIZE` 仅约束市价单。
  - `MIN_NOTIONAL`：`"defines the minimum notional value allowed for an order on a symbol. An order's notional value is the price * quantity. Since MARKET orders have no price, the mark price is used."`
  - `[实录]` BTCUSDT：`pricePrecision=2, quantityPrecision=3`，`PRICE_FILTER.tickSize=0.10`，`LOT_SIZE.stepSize=0.001, minQty=0.001, maxQty=1000`，`MIN_NOTIONAL.notional=50`，另有 `MARKET_LOT_SIZE/MAX_NUM_ORDERS/PERCENT_PRICE/POSITION_RISK_CONTROL`。
- 核对结论：**解析必须按 `filterType` 匹配取 `tickSize/stepSize/notional`，禁止用 `pricePrecision/quantityPrecision` 当步长**；顶层与 symbol 未知字段一律忽略；`rateLimits` 以响应内容为准而非硬编码（见 1.5）。

### 1.2 `GET /fapi/v1/depth`（Order Book 快照）
- 官方 URL：同上（Order Book 节），2026-12-31 访问。
- 参数原文：`symbol` string required；`limit` integer·int64·max 1000，`"Valid limits:[5, 10, 20, 50, 100, 500, 1000]"`，`Default: 500`。
- Weight 原文（按 limit 分级）：`5, 10, 20, 50 → 2`；`100 → 5`；`500 → 10`；`1000 → 20`。原文附注：`"Retail Price Improvement(RPI) orders are not visible and excluded in the response message."`
- 响应字段：`lastUpdateId`(int64)、`E`（`"Message output time"`）、`T`（`"Transaction time"`）、`bids[]`（每项 `[price, quantity]`，2 元字符串数组）、`asks[]`（同）。**文档未明文写排序方向**；`[实录]` `rest_depth_BTCUSDT.json`：`bids` 价格严格降序、`asks` 严格升序，`bids/asks` 各 1000 档，`lastUpdateId=12593338839746`，`E=1798723405080`，`T=1798723405075`（`E-T=5ms`）（2026-12-31 最终重录，mid-stream 抓取）。`[推断]` 本地解析按“bids 降序、asks 升序”假设并保留原始顺序校验。
- 核对结论：实现 weight 直接用官方值 2/5/10/20（此前保守值 5/25/50 已作废）；`limit` 只能取 7 个枚举值之一；时间字段为毫秒 epoch。

### 1.3 WebSocket 公开行情流
- 官方 URL（均 2026-12-31 访问）：
  - Connect：`https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/Connect`
  - 路由变更通知：`.../websocket-market-streams/Important-WebSocket-Change-Notice`
  - API Reference 流字段：`https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams`（Public 组）与 `.../api/ws-streams/market`（Market 组）
  - 动态订阅：`.../websocket-market-streams/Live-Subscribing-Unsubscribing-to-streams`

**（a）连接 URL 与路由（最重要变更，直接解释实录中 aggTrade/markPrice 为 0 消息）**
- 原文：`Base Url: wss://fstream.binance.com`；`Public (high-frequency public market data): wss://fstream.binance.com/public`；`Market (regular market data): wss://fstream.binance.com/market`；`Private (user data): wss://fstream.binance.com/private`。两种模式：`/ws/<streamName>` 与 `/stream?streams=<s1>/<s2>`（Market 示例：`wss://fstream.binance.com/market/stream?streams=bnbusdt@aggTrade/btcusdt@markPrice`）。
- 原文：`"Connections that do not include a routed path (/public, /market, or /private) will only receive data from the Public endpoint. Streams belonging to /market or /private will not push data on unrouted connections... wss://fstream.binance.com/ws/btcusdt@markPrice will not (since @markPrice belongs to /market)."`
- 变更通知原文：`Legacy URLs will remain available until 2026-04-23`；`"After the upgrade, any connections not migrated will ONLY be able to receive data from wss://fstream.binance.com/public."`；流归属摘录：**Public** = `<symbol>@bookTicker`、`!bookTicker`、`<symbol>@depth<levels>`、`<symbol>@depth`（支持 `@500ms`/`@100ms`）；**Market** = `<symbol>@aggTrade`、`<symbol>@markPrice`/`@markPrice@1s`、`!markPrice@arr`、kline、ticker、`@forceOrder`、`!contractInfo` 等。
- `[实录]` 早期用旧式无路由 URL `wss://fstream.binance.com/stream?streams=btcusdt@depth@100ms/btcusdt@aggTrade/btcusdt@markPrice@1s` 录到 441 条且全部为 `depthUpdate`，`aggTrade/markPrice@1s` 0 条；这正好验证了官方路由规则（未带路由的连接只收 Public 组），不能据此认定 aggTrade/markPrice 下线。**最终录制（2026-12-31）已改用双连接**：`public` = `wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms/btcusdt@bookTicker`（2723 条：bookTicker 2584、depthUpdate 139），`market` = `wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s`（199 条：aggTrade 184、markPriceUpdate 15），合计 2922 条、窗口 15.09s、`error=null`。脚本每次运行还做 8s 对照探测并写入 `meta.websocket.aggTrade_markPrice_probe`：`legacy_unrouted = 0` 条、`market_routed = 112` 条（aggTrade 104 + markPriceUpdate 8），`outcome=legacy_unrouted_silent_market_routed_delivers`。核对结论：实现必须拆分连接：订单簿/bookTicker 走 `/public`，aggTrade/markPrice 走 `/market`；不要把两类流拼在同一个 URL。
- 合并流包装原文：`{"stream":"<streamName>","data":<rawPayload>}`；`"All symbols for streams are lowercase"`。

**（b）字段（API Reference 原文注释）**
- `<symbol>@depth@100ms`（`{symbol}@depth@{updateSpeed}`，Update Speed：`250ms, 500ms, 100ms`）：`e`=Event type(`depthUpdate`)、`E`=Event time、`T`=Transaction time、`s`=Symbol、`U`=First update ID in the event、`u`=Final update ID in the event、`pu`=`"Final update ID in the previous stream event"`、`b`=Bid updates（`[price, quantity]`）、`a`=Ask updates；`ps`=Pair symbol、`st`=Symbol type(`1`=UM, `2`=CM) 为 CM 迁移后新增字段。`[实录]` 最终录制 139 条 `depthUpdate` 均含 `ps:"BTCUSDT"`、`st:1`，与官方一致；`u` 严格递增；保留的 130 条（丢弃 `u <= lastUpdateId` 9 条）中 129/129 对相邻事件满足 `pu == 上一条 u`；但 `U <= 上一条 u + 1` 为 0/138 成立（真实数据里 `U` 可远大于上一条 `u + 1`，说明 USD-M 不能用 Spot 的 `U==prev u+1` 连续性判断，连续性键是 `pu`）。单条消息最多 588 个 bid 档/525 个 ask 档，共 11284 个档位条目中 1210 条十进制数量为 0（删除语义真实出现）。`E-T` 集中在 1–6ms。
- `<symbol>@aggTrade`（Market，Update Speed `100ms`）：原文 `"aggregated for fills with same price and taking side every 100 milliseconds. Only market trades will be aggregated, which means the insurance fund trades and ADL trades won't be aggregated."` 字段：`e`(`aggTrade`)、`E`=Event time、`a`=Aggregate trade ID、`s`=Symbol、`p`=Price、`q`=Quantity with all the market trades、`f`=First trade ID、`l`=Last trade ID、`T`=Trade time、`m`=`Is the buyer the market maker?`；另有 `nq`（`"Normal quantity without the trades involving RPI orders"`）与 `st`。
- `<symbol>@markPrice@1s`（Market）：原文 `"Mark price and funding rate for a single symbol pushed every 3 seconds or every second."` 字段：`e`(`markPriceUpdate`)、`E`=Event time、`s`=Symbol、`p`=Mark price、`i`=Index price、`P`=Estimated Settle Price（仅结算前最后一小时有用）、`r`=Funding rate、`T`=**Next funding time**（注意不是交易时间）；另有 `ap`（Mark price moving average）、`st`。
- `<symbol>@bookTicker`（Public，Update Speed `Real-time`）：原文 `"Pushes any update to the best bid or ask's price or quantity in real-time for a specified symbol."` 字段：`e`(`bookTicker`)、`u`=order book updateId、`E`、`T`、`s`、`ps`、`b`=best bid price、`B`=best bid qty、`a`=best ask price、`A`=best ask qty、`st`。`!bookTicker` 为 `5s` 推送且同为 Public。
- **`<symbol>@trade`：官方 USD-M WebSocket Market Streams 端点清单（`llms.txt` 的 20 个流 + Public/Market 两组页面）中不存在该流，仅存在 `@aggTrade`**。`[实录]` 最终 `ws_stream.jsonl` 每行 `{"recv_ts_ns","source":"public"|"market","msg":<原始 {"stream","data"}>}`，包含 `depthUpdate` 139、`bookTicker` 2584、`aggTrade` 184、`markPriceUpdate` 15，`meta.json` 同时记录 `aggTrade_markPrice_probe`；脚本已移除 `btcusdt@trade`。核对结论：**@trade 标记为“未能从官方文档核实（官方流清单无此项）”，P2 不实现、不作为成交数据源**；成交数据用 `/market` 的 `@aggTrade`（或 REST `/fapi/v1/aggTrades`、`/fapi/v1/trades`）。
- 核对结论：`@depth` 属 Public、`@aggTrade`/`@markPrice` 属 Market，**必须分连接**；`@bookTicker` 属 Public 可实时得到最优买卖价。

**（c）连接限制（Connect 原文）**
- `"A single connection is only valid for 24 hours; expect to be disconnected at the 24 hour mark"`。
- `"The websocket server will send a ping frame every 3 minutes. If the websocket server does not receive a pong frame back from the connection within a 10 minute period, the connection will be disconnected. Unsolicited pong frames are allowed (the client can send pong frames at a frequency higher than every 15 minutes to maintain the connection)."` → 客户端按 WS 协议自动回 pong（tokio-tungstenite 默认行为需确认开启），并主动 24h 重连。
- `"WebSocket connections have a limit of 10 incoming messages per second."`（入站=客户端发往服务端）；`"A connection that goes beyond the limit will be disconnected; IPs that are repeatedly disconnected may be banned."`；`"A single connection can listen to a maximum of 1024 streams."`
- 动态订阅：`{"method":"SUBSCRIBE","params":["btcusdt@aggTrade"],"id":1}` → `{"result":null,"id":1}`；`id` 为 unsigned INT；错误形如 `{"code":2,"msg":"..."}`（无 `result`/`id`）。

### 1.4 本地订单簿同步规则（USD-M 官方原文，逐条）
- 官方 URL：`https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/How-to-manage-a-local-order-book-correctly`，2026-12-31 访问。原文（保留其不寻常的 `<`/`<=` 写法）：
  1. `Open a stream to wss://fstream.binance.com/public/stream?streams=btcusdt@depth.`
  2. `Buffer the events you receive from the stream. For same price, latest received update covers the previous one.`
  3. `Get a depth snapshot from https://fapi.binance.com/fapi/v1/depth?symbol=BTCUSDT&limit=1000 .`
  4. `Drop any event where u is < lastUpdateId in the snapshot.`
  5. `The first processed event should have U <= lastUpdateId AND u >= lastUpdateId`（`U = firstUpdateId ... u = finalUpdateId ... lastUpdateId = the update ID you got from the REST depth snapshot`）。
  6. `While listening to the stream, each new event's pu should be equal to the previous event's u, otherwise initialize the process from step 3.`
  7. `The data in each event is the absolute quantity for a price level.`
  8. `If the quantity is 0, remove the price level.`
  9. `Receiving an event that removes a price level that is not in your local order book can happen and is normal.`
- Spot 版（官方 GitHub：`https://github.com/binance/binance-spot-api-docs/blob/master/web-socket-streams.md`，2026-12-31 访问）关键差异原文：`If the lastUpdateId from the snapshot is strictly less than the U from step 2, go back to step 3.`；`discard any event where u is <= lastUpdateId of the snapshot. The first buffered event should now have lastUpdateId within its [U;u] range.`；`If the event last update ID (u) is less than the update ID of your local order book, ignore the event.`；`If the event first update ID (U) is greater than the update ID of your local order book + 1, you have missed some events. Discard your local order book and restart...`；`Normally, U of the next event is equal to u + 1 of the previous event.`；Spot 无 `pu` 字段。
- 对比与核对结论：

| 维度 | USD-M Futures | Spot |
| --- | --- | --- |
| 连续性键 | `pu == 上一事件 u`（不满足→从取快照重来） | `U == 上一事件 u + 1`（`U > 本地+1` 即缺口） |
| 首事件接纳 | 官方写 `U <= lastUpdateId AND u >= lastUpdateId`；之前丢弃 `u < lastUpdateId` | 官方写快照 `lastUpdateId ∈ [U;u]`，丢弃 `u <= lastUpdateId` |
| 快照过旧 | 无“lastUpdateId < 首事件 U 则重取”明文（但由步骤 5 必然推得：若不满足即不能应用，应重取快照） | 明文要求 `lastUpdateId < U` 则回到取快照 |
| 数量语义 | 绝对量；0=删档；删除不存在档位属正常 | 同左 |
| 缓冲要求 | 先开流缓冲、再取快照（步骤 1→3） | 同左，且记录首事件 `U` |

  实现建议：以 `pu` 链为准；首事件要求 `U <= lastUpdateId <= u`，否则重取快照重试；`u < lastUpdateId` 丢弃（保守可同时丢弃 `u == lastUpdateId`，与 Spot 对齐无副作用）。
- `[实录]` 对齐性（2026-12-31 最终重录）：脚本先开 `/public` 连接缓冲 `depthUpdate`，收到第 2 条 depth 后中途抓取 `rest_depth_BTCUSDT.json`（`lastUpdateId=12593338839746`）并实时校验、失败最多重抓 3 次。结果：depth 共 139 条，丢弃 `u <= lastUpdateId` 9 条，保留 130 条；首个保留事件 `U=12593338839420, u=12593338847487, pu=12593338839394`，满足 `U <= lastUpdateId < u` 且 `U <= lastUpdateId+1 <= u`；`pu` 链 129/129 连续、`u` 严格递增，`sync_alignment.accepted=true`。**该对 fixture 可直接拼接回放**（回放产出 1 个 snapshot + 130 个 delta、0 gap），测试与 `quant-binance`/`market-gateway` 均已按此断言。

### 1.5 限速（REST 权重与 429/418）
- 官方 URL：`https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/general-info`（及 common-definition），2026-12-31 访问。
- 原文：`"Every request will contain X-MBX-USED-WEIGHT-(intervalNum)(intervalLetter) in the response headers which has the current used weight for the IP for all request rate limiters defined."` → 1 分钟窗口头名为 `X-MBX-USED-WEIGHT-1M`。`"Each route has a weight which determines for the number of requests each endpoint counts for."`
- 预算：`[官方]` common-definition 的 `Rate limiters` 列出 `REQUEST_WEIGHT / interval MINUTE / intervalNum 1 / limit 2400` 与 `ORDERS / MINUTE / 1 / 1200`；`[实录]` `exchangeInfo.rateLimits` = `[{REQUEST_WEIGHT,MINUTE,1,2400},{ORDERS,MINUTE,1,1200},{ORDERS,SECOND,10,300}]`。→ 公开只读预算 **2400 weight/min per IP**。
- 原文：`"HTTP 429 return code is used when breaking a request rate limit."`；`"HTTP 418 return code is used when an IP has been auto-banned for continuing to send requests after receiving 429 codes."`；`"Repeatedly violating rate limits and/or failing to back off after receiving 429s will result in an automated IP ban (HTTP status 418)."`；`"IP bans are tracked and scale in duration for repeat offenders, from 2 minutes to 3 days."`；`"The limits on the API are based on the IPs, not the API keys."`
- `Retry-After`：**USD-M general-info 页未出现该词**；Spot general-info（`https://developers.binance.com/en/docs/llms-full.txt` 中 `api/v3` 小节）原文 `"A Retry-After header is sent with a 418 or 429 responses and will give the number of seconds required to wait..."`。→ 对 USD-M 标记为“未在官方 USD-M 文档核实”；保守策略：若 429/418 响应带 `Retry-After` 则按其秒数等待（加抖动），否则指数退避并暂停该 IP 全部请求；收到 429 后绝不再立即重试。
- Order 相关：`X-MBX-ORDER-COUNT-*` 仅出现在订单响应；公开行情不会出现；`exchangeInfo.rateLimits` 中的 `ORDERS` 条目解析时忽略。

### 1.6 其它公开只读端点（官方 API Reference，同 1.1 的 URL，2026-12-31）
| 端点 | 请求参数（原文摘要） | Weight（原文） | 核心响应字段 |
| --- | --- | --- | --- |
| `GET /fapi/v1/premiumIndex`（Mark Price and Funding Rate） | `symbol` 可选 | `1 with symbol, 10 without symbol` | `symbol, markPrice, indexPrice, estimatedSettlePrice, lastFundingRate, interestRate, nextFundingTime, time`（带 symbol 单对象，否则数组） |
| `GET /fapi/v1/fundingRate`（Get Funding Rate History） | `symbol` 可选、`startTime`(ms, INCLUSIVE)、`endTime`(ms, INCLUSIVE)、`limit` max 1000 默认 100 | `limit<=200: share 500/5min/IP rate limit with GET /fapi/v1/fundingInfo`；`limit>200: 100/5min/IP` | `symbol, fundingRate, fundingTime, markPrice, rateType`(`Regular`/`Special`)；升序；不传时间默认最近 200 条 |
| `GET /fapi/v1/openInterest` | `symbol` required | `1` | `openInterest, symbol, time` |
| `GET /fapi/v1/ticker/24hr` | `symbol` 可选（`"Careful when accessing this with no symbol."`） | `1` 单 symbol；省略 symbol 为 `40` | `symbol, priceChange, priceChangePercent, weightedAvgPrice, lastPrice, lastQty, openPrice, highPrice, lowPrice, volume, quoteVolume, openTime, closeTime, firstId, lastId, count` |
- 核对结论：`premiumIndex` 无 symbol 时 weight 10、`ticker/24hr` 无 symbol 时 40，必须计入本地预算；`fundingRate` 是独立的 5 分钟窗口限流（非 weight/min 口径），建议低频轮询并单独计数。

---

## 2. Hyperliquid

### 2.1 `POST https://api.hyperliquid.xyz/info` — `type=meta`
- 官方 URL：`https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint/perpetuals`（Retrieve perpetuals metadata），`https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint`，2026-12-31 访问。方法 `POST`，Header `Content-Type: application/json` 必填。
- 请求体：`type*="meta"`；`dex`（原文 `"Perp dex name. Defaults to the empty string which represents the first perp dex."`）。
- 响应：`universe[]`（元素：`name`、`szDecimals`、`maxLeverage`、`marginTableId`、`onlyIsolated`（原文 `deprecated. Means either "strictIsolated" or "noCross"`）、`marginMode`（原文 `"strictIsolated" means margin cannot be removed, "noCross" means only isolated margin allowed`）、`isDelisted`、HIP-3 示例另有 `growthMode`/`lastGrowthModeChangeTime`）、`marginTables`、`collateralToken`。
- `[实录]` `rest_meta.json`：235 个 universe；BTC：`{szDecimals:5,name:"BTC",maxLeverage:40,marginTableId:56}`（示例值 50 与线上不同，勿硬编码）；字段并集 `{marginMode,name,onlyIsolated,isDelisted,szDecimals,maxLeverage,marginTableId}`；`onlyIsolated` 取值 `{缺失, true}`；`szDecimals ∈ {0..5}`。
- 核对结论：以 `universe[]` 顺序作为资产索引来源；`onlyIsolated` 已废弃，优先读 `marginMode`；`name` 原样使用（见 2.8）。

### 2.2 `type=metaAndAssetCtxs`
- 官方 URL：同 2.1（Retrieve perpetuals asset contexts），2026-12-31 访问。请求体：`type*="metaAndAssetCtxs"`，可选 `dex`（同上语义）。
- 响应：`[meta, ctxs]` 两元素数组；`meta` 结构同 `meta` 响应，`ctxs[i]` 对应 `universe[i]`（官方在 `pac` 通道写明 `"Each ctxs array is in the same order as that dex's universe."`；`[实录]` `meta.json` 记录 `ctxs_index_alignment: "ctxs[i] corresponds to universe[i]"`，`universe_count == ctxs_count == 235`）。
- ctx 字段（官方示例键 + `[实录]` BTC）：`funding:"0.0000125"`、`openInterest:"54667.43882"`、`prevDayPx:"48668.0"`、`dayNtlVlm:"3953756605.091..."`、`premium:"-0.0001763668"`、`oraclePx:"51030.0"`、`markPx:"51021.0"`、`midPx:"51020.5"`、`impactPxs:["51020.0","51021.0"]`、`dayBaseVlm:"79122.67809"`。官方 HIP-3 示例出现 `premium:null`、`midPx:null`、`impactPxs:null` → 这些字段可空。**官方页面只给示例 JSON，未给逐字段文字定义**（字段语义名即文档全部信息）。
- 核对结论：`premium/midPx/impactPxs` 必须按 `Option<...>` 解析；`funding` 为字符串小数（按原始字符串保留精度）；不要假设 ctx 字段集合固定。

### 2.3 `type=l2Book`（REST 快照）
- 官方 URL：`https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint`（L2 book snapshot），2026-12-31 访问。
- 原文：`"Returns at most 20 levels per side"`；参数 `type*="l2Book"`、`coin*`、可选 `nSigFigs`（`2, 3, 4, 5, and null, which means full precision`）、`mantissa`（仅当 `nSigFigs=5`，取值 `1, 2, 5`）。
- 响应：`{coin, time, levels: [bids, asks]}`，档位 `{px, sz, n}`（示例注释 `n: 17 // number of levels`）。官方示例 `time: 1754450974231`；`[实录]` `rest_l2book_BTC.json`（最终重录）：`time=1798723380156`（13 位毫秒 epoch），每侧 20 档，bids 降序、asks 升序。
- 核对结论：`time` 为毫秒（与实录一致，官方示例数值亦为 ms 量级，但文档未写单位文字）；`n` 官方注释“number of levels”，WS 类型里写“number of orders”，语义按“该价位订单数”处理且不参与撮合计算。

### 2.4 WebSocket `wss://api.hyperliquid.xyz/ws`
- 官方 URL：`https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket`、`.../websocket/subscriptions`，2026-12-31 访问。
- 订阅信封（原文）：`{ "method": "subscribe", "subscription": { ... } }`；取消订阅 `{"method":"unsubscribe","subscription":{...}}`（需与原订阅匹配）。成功回执：`channel="subscriptionResponse"`，`data` 为原订阅（官方示例 `{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"SOL"}}}`）；`"The server will then start sending messages with the channel property set to the corresponding subscription type"`。
- `[实录]` 早期录制曾误发裸订阅 `{"type":"l2Book","coin":"BTC"}`（缺 `method/subscription` 外壳），服务器返回 3 条 `{"channel":"error","data":"Error parsing JSON into valid websocket request: {\"type\":\"l2Book\",\"coin\":\"BTC\"}"}`，没有任何行情数据；这证明信封必须带 `method`。**最终重录（2026-12-31）已修正信封**，`ws_l2book_trades_ctx.jsonl` 共 103 条、45.001s：`subscriptionResponse` 3、`l2Book` 3、`trades` 51 条消息（196 笔成交）、`activeAssetCtx` 45、`pong` 1，无 `error` 通道消息，`meta.websocket.error=null`；`{"method":"ping"}` 得到 `{"channel":"pong"}`。核对结论：信封必须是 `{"method":"subscribe","subscription":{...}}`；`error` 通道真实存在但**官方订阅页未文档化**（见第 4 节）。
- 频道（官方订阅类型原文）：
  - `l2Book`：`{ "type": "l2Book", "coin": "<coin_symbol>" }`（可选 `nSigFigs`/`mantissa`），Data format `WsBook { coin: string; levels: [Array<WsLevel>, Array<WsLevel>]; time: number; }`，`WsLevel { px; sz; n }`。官方原文：`"WsBook: Order book snapshot updates."`、注释 `"// Snapshot feed, pushed on each block that is at least 0.5 since last push"`（0.5 的单位未写明）。**`l2Book` 每条都是全量快照（直接整体替换本地簿，无增量 diff、无序列号）**；官方另有较新的 `l2` 频道才是“snapshot + incremental diffs”（`WsL2Diff` 带 `r`/`l`），P2 若选 `l2Book` 不要混用两者语义。
  - `trades`：`{ "type": "trades", "coin": "<coin_symbol>" }`，Data format `WsTrade[]`（`data` 为数组）：`coin, side, px, sz, hash, time, tid, users:[buyer, seller]`；`side` 取值按官方 Notation：`"B = Bid = Buy, A = Ask = Short. Side is aggressing side for trades."`。`tid` 注释：`"50-bit hash of (buyer_oid, seller_oid). For a globally unique trade id, use (block_time, coin, tid)"`。
  - `activeAssetCtx`：`{ "type": "activeAssetCtx", "coin": "<coin_symbol>" }`，Data format `WsActiveAssetCtx { coin: string; ctx: PerpsAssetCtx }`；`PerpsAssetCtx = { dayNtlVlm, prevDayPx, markPx, midPx?: string | null, funding, openInterest, oraclePx }`（官方 TS 类型；不含 REST ctx 的 `premium/impactPxs/dayBaseVlm`，解析须容忍两者差异）。
  - `pong`：`{"channel":"pong"}`（见 2.5）。`error`：官方未列。
- 时间单位：WS 文档仅对 `Candle.t/T` 标注 `millis`；`WsBook.time` 未标单位。`[推断]` 按毫秒处理（REST 示例与 `[实录]` 均为 13 位 ms）。
- 档位顺序：**官方未明文写排序**；官方 REST/WS 示例与 `[实录]` 均为 bids 价格降序、asks 升序。`[推断]` 不可假定去重/排序由服务端保证，解析后可校验并归一化。

### 2.5 心跳/保活
- 官方 URL：`https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/timeouts-and-heartbeats`，2026-12-31 访问。
- 原文：`"The server will close any connection if it hasn't sent a message to it in the last 60 seconds. If you are subscribing to a channel that doesn't receive messages every 60 seconds, you can send heartbeat messages to keep your connection alive."` 格式 `{ "method": "ping" }` → 响应 `{ "channel": "pong" }`。
- 另：`websocket` 页原文 `"all automated users should handle disconnects from the server side and gracefully reconnect. Disconnection from API servers may happen periodically and without announcement."`（无 24h 固定断连说明）。
- 核对结论：服务端 60s 无出站即断开；推荐每 20–30s 发 `{"method":"ping"}`（或按入站静默 >25s 触发），10s 内未收 `pong` 视为僵死连接并重连；重连后重新订阅（`l2Book` 全量快照天然自愈）。

### 2.6 限速
- 官方 URL：`https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits`，2026-12-31 访问。
- REST 原文：`"REST requests share an aggregated weight limit of 1200 per minute."`（per IP）。权重：`info` 中 `l2Book, allMids, clearinghouseState, orderStatus, spotClearinghouseState, exchangeStatus` 权重 **2**；`userRole` 权重 **60**；**`All other documented info requests have weight 20`** → `meta`、`metaAndAssetCtxs`、`perpDexs`、`allPerpMetas` 均为 **20 weight**（1200/min 预算下理论 ≤60 次/分钟，必须缓存元数据，禁止每次请求都拉 meta）。部分 info 按返回条目数追加权重：`recentTrades, historicalOrders, userFills, userFillsByTime, fundingHistory, userFunding, ...` 每 20 条加权重；`candleSnapshot` 每 60 条加。`explorer` 请求权重 40。`exchange` 动作权重 `1 + floor(batch_length/40)`（P2 不涉及）。
- WS 原文上限：`Maximum of 10 websocket connections`；`Maximum of 30 new websocket connections per minute`；`Maximum of 1000 websocket subscriptions`；`Maximum of 10 unique users across user-specific websocket subscriptions`；`Maximum of 2000 messages sent to Hyperliquid per minute across all websocket connections`；`Maximum of 100 simultaneous inflight post messages across all websocket connections`。
- 核对结论：REST 客户端需自建 1200/min 令牌桶按 **权重 2（l2Book）/20（meta 族）** 计数并在响应异常时退避（官方未给 429 响应体格式，按通用 HTTP 处理）；WS 订阅数 ≤1000、连接数 ≤10、新建连接 ≤30/min；ping 计入 2000 条/分钟出站配额（20–30s 一次远低于上限）。

### 2.7 HIP-3（builder-deployed perps）
- 官方 URL：`https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-3-builder-deployed-perpetuals`、`.../for-developers/api/asset-ids`、`.../for-developers/api/info-endpoint/perpetuals`，2026-12-31 访问。
- 已核实原文：
  - HIP-3 页：`"The Hyperliquid protocol supports permissionless builder-deployed perps (HIP-3)"`；`"each perp dex features independent margining, order books, and deployer settings"`；`"Any quote asset can be used as the collateral asset for a dex."`；主网部署门槛 `"The staking requirement for mainnet will be 500k HYPE"`。
  - Asset IDs 页：`"Builder-deployed perps expect 100000 + perp_dex_index * 10000 + index_in_meta. For example, test:ABC on testnet has perp_dex_index = 1, index_in_meta = 0, asset = 110000. Note that builder-deployed perps always have name in the format {dex}:{coin}."`
  - 查询方式：`type="perpDexs"` 返回 `[null, {name, fullName, deployer, ...}]`（元素 0 为 `null` 代表第一个/主 perp dex）；`type="meta"`/`"metaAndAssetCtxs"` 带 `dex`（`"Perp dex name. Defaults to the empty string which represents the first perp dex."`）；`type="allPerpMetas"` 返回所有 dex 的 meta；HIP-3 dex 的 `metaAndAssetCtxs` 中 universe 形如 `xyz:XYZ100`、`xyz:TSLA`。
  - 文档其他位置原文：`candleSnapshot` 的 `req.coin` 说明 `"For HIP-3, you need to prefix with the dex name, e.g. "xyz:XYZ100""`。
- 未能从官方文档核实 / 待验证假设：
  - `[未核实]` HIP-3 资产在 WS `l2Book`/`trades`/`activeAssetCtx` 订阅中的 `coin` 写法（官方仅给 `candleSnapshot` 与命名规则；按 `{dex}:{coin}` 直接填入是 `[推断]`，且订阅对象无 `dex` 字段）。
  - `[未核实]` `metaAndAssetCtxs` 响应是否含 `dex` 字段、HIP-3 `activeAssetCtx` 的 `ctx` 是否与主 dex 同构；`perpDexs` 列表与 `perp_dex_index` 的对应是否严格为数组下标（官方 asset-ids 仅给公式与示例）。
  - `[未核实]` HIP-3 的 `meta` 中 universe 名称是否可能含除 `:` 外字符、以及 `collateralToken` 非 0 时计价/保证金单位。
- 保守策略（写入 TODO）：P2 默认只接第一个（主）perp dex（`dex=""` 或省略）；符号带 `:` 的资产识别为 builder perp，默认**不订阅**或只做 `meta`/`l2Book`（coin 原样传 `{dex}:{coin}`）探测并记录；`perpDexs` 与 `allPerpMetas` 仅做只读发现，不假设抵押品为 USDC。

### 2.8 符号规范化
- 官方 URL：Notation `https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/notation`；info-endpoint（Perpetuals vs Spot 段落）；asset-ids；2026-12-31 访问。
- 原文：`"For perpetuals coin is the name returned in the meta response. For Spot, coin should be PURR/USDC for PURR, and @{index} e.g. @1 for all other spot tokens..."`；spot 示例 `"@107"`、`"PURR/USDC"`；builder perp `"{dex}:{coin}"`；outcome `"#<encoding>"`（asset-ids 页）。
- 永续命名 `[实录]`：235 个 name 全为 ASCII 字母数字，无 `/`、`@`、`:`；带 `k` 前缀：`kPEPE, kSHIB, kBONK, kLUNC, kFLOKI, kDOGS, kNEIRO`。**官方文档未解释 `k` 前缀含义**（不自行换算 1000 倍，按 `meta.universe[].name` 原样标识）。
- 计价/抵押：主 perp dex 以保证金资产 USDC 计价（rate-limits 页以 USDC 计成交量；`meta` 示例 `"collateralToken":0`）；HIP-3 显式允许任意 quote asset 作抵押，故“USDC”只对主 dex 成立。B 符号形如 `BTCUSDT`（base+quote 拼接，无分隔符），H 符号形如 `BTC`（无 quote 后缀）。
- 规范化建议：Venue 内 canonical = 交易所原始 `name`；对外部统一符号时 H 侧拼 `BTC-USD` 类需显式规则并保留原始串；判别规则：以 `@` 开头或含 `/` → spot；含 `:` → builder perp；纯字母数字 → 主 dex perp（此判别为 `[推断]`，来自官方示例与实录）。

---

## 3. 差异对照表（Binance USD-M vs Hyperliquid）

| 维度 | Binance USD-M Futures | Hyperliquid |
| --- | --- | --- |
| 订单簿模型 | 增量 `depthUpdate`（`b`/`a` 为绝对量，0=删档）+ 独立 REST 快照 `/fapi/v1/depth` 拼装 | `l2Book` WS 每条为**全量快照**（≤20 档/侧），直接替换；另有 `l2` 频道才是 snapshot+diff（P2 不用） |
| 序列校验 | `U/u/pu`：首事件 `U<=lastUpdateId<=u`，后续 `pu==上一 u`，否则重取快照 | 无序列号；快照自愈，仅可按 `time` 单调性做丢弃/告警（`[推断]`） |
| 时间与时基 | `E/T/U/u/pu` 为 ms epoch；`E`=消息输出时间、`T`=成交/交易时间 | `time` 数字（ms 量级，未明文标单位）；`trades[].time`；无交易所时钟接口要求 |
| 订阅信封 | URL 路径/查询串（`/public/stream?streams=a/b`、`/market/...`）或 JSON `{"method":"SUBSCRIBE","params":[...],"id":N}` | JSON `{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}`，回执 `channel="subscriptionResponse"`，失败 `channel="error"`（未文档化） |
| 路由 | **必须分路由**：`/public`（depth/bookTicker）与 `/market`（aggTrade/markPrice）不能混在无路由/同一连接 | 单一 URL `wss://api.hyperliquid.xyz/ws`，无路由概念 |
| 心跳 | 服务端每 3 分钟发 ping frame，10 分钟无 pong 断开；连接最长 24h | 应用层 `{"method":"ping"}`→`{"channel":"pong"}`；服务端 60s 无出站消息即关连接；无固定 24h 说明 |
| 连接/消息限额 | 单连接 ≤1024 流；入站 ≤10 msg/s；超限断连、反复可封 IP | ≤10 连接；≤30 新连接/min；≤1000 订阅；出站 ≤2000 msg/min（全连接合计）；≤100 inflight post |
| REST 限速 | 2400 weight/min/IP（`X-MBX-USED-WEIGHT-1M`）；429→418 封禁（2 分钟–3 天） | 1200 weight/min/IP（REST 合计）；`meta*`=20、`l2Book`=2；未公开 429 响应格式 |
| 快照分页/深度 | `limit∈{5,10,20,50,100,500,1000}`，默认 500，weight 2/5/10/20 | REST `l2Book` 固定最多 20 档/侧，无可调深度 |

---

## 4. 无法核实项与风险（逐条 + 保守策略，进 TODO）

| # | 项 | 状态 | 保守策略（TODO） |
| --- | --- | --- | --- |
| R1 | USD-M `Retry-After` 头 | USD-M 文档未写（仅 Spot 文档明确） | 若 429/418 带 `Retry-After` 则按其秒数+jitter 等待，否则指数退避（底 5s、上限 60s）并熔断该 IP 全部请求；日志记录响应头 |
| R2 | USD-M `<symbol>@trade` | 官方流清单无此流；最终录制仅含 `@aggTrade`（184 条）与 `@bookTicker` 等，无 `@trade` | 不实现 `@trade`；成交只用 `/market` 的 `@aggTrade`；录制脚本已移除 `@trade` 并重录，`meta.json` 含 `aggTrade_markPrice_probe` |
| R3 | 实录 `aggTrade`/`markPrice` 0 消息原因 | 已由官方路由规则解释（旧 URL 只收 Public）；最终录制已改用 `/public` + `/market` 双连接并录到 2922 条 | 已落实：脚本用 `/public/stream`（depth/bookTicker）与 `/market/stream`（aggTrade/markPrice@1s）；不得写成“流已下线” |
| R4 | 官方 `How-to-manage` USD-M 步骤 4/5 的 `<`/`<=` 不对称 | 原文如此；无更新公告解释 | 首事件严格按 `U <= lastUpdateId <= u` 接纳；`u < lastUpdateId` 丢弃（额外丢弃 `u == lastUpdateId` 亦安全）；不满足则重取快照重试，重试上限后告警 |
| R5 | USD-M `/fapi/v1/depth` 档位排序 | 文档未明文 | 解析后断言 bids 降序/asks 升序，异常则排序或拒绝该快照并记录 |
| R6 | `depth@100ms` 的 `ps`/`st` 字段与 250ms 更新档 | `ps/st` 仅在“After CM migration”注记；Update Speed 散文含 250ms 但枚举只有 100ms/500ms | 解析忽略未知字段、`st` 非 1 的 symbol 事件丢弃或告警；只用 `@100ms`/`@500ms` |
| R7 | `@depth` 首事件与快照的实录不可对齐 | 已解决：最终录制按“先开 `/public` 缓冲→mid-stream 取快照（失败重抓最多 3 次）”完成对齐（`lastUpdateId=12593338839746`，丢 9 条/保留 130 条，`pu` 链 129/129 连续） | fixture 可直接回放验证同步；mock server 继续覆盖缺口/重连/限流分支 |
| R8 | HL `WsBook.time` 单位 | 文档未明文标 ms | 按 ms；解析时断言 `>1e12` 否则按秒换算并告警 |
| R9 | HL `l2Book` 档位排序与 `n` 语义 | 文档未明文，示例 bids 降序/asks 升序；`n` 注释“levels” vs “orders” | 假定 bids 降序/asks 升序并校验；`n` 只做辅助字段，不参与撮合/价格计算 |
| R10 | HL `error` 通道与订阅失败形态 | 官方订阅页未文档化；实录见 `{"channel":"error","data":"..."}` | 解析任何 `channel=="error"` 为订阅失败：记录 `data`、标记该订阅未就绪并按退避重发 `subscribe`；不把错误当行情 |
| R11 | HL WS 快照推送频率“0.5”单位 | 原文 `at least 0.5 since last push` 未写单位 | 不做频率假设；按事件驱动处理；监控消息速率 |
| R12 | HL 429/断连/保留连接的具体信号 | 文档未给 429 响应体、未给 WS 关停码 | HTTP 429/5xx 一律退避重试（读 `Retry-After` 若存在）；WS 断连指数退避（1s→30s 上限+jitter）后重连并重新订阅 |
| R13 | HIP-3 WS 订阅命名、`metaAndAssetCtxs` 对齐细节、抵押品 | 官方未明文（见 2.7） | 默认只接主 dex；含 `:` 的 coin 原样透传但默认不订阅，需配置显式开启；不假设 USDC 计价；`perpDexs`/`allPerpMetas` 只读发现 |
| R14 | HL `k` 前缀永续与 `name` 字符集 | 官方无前缀说明；实录全部 ASCII 字母数字 | 以 `meta.universe[].name` 原样为 canonical；拒绝空串/含空白名称；不做前缀重写 |
| R15 | HL `activeAssetCtx` ctx 字段集与 REST ctx 不同 | 官方 TS 类型少 `premium/impactPxs/dayBaseVlm` | 两处用不同结构体或 `Option` 字段解析，缺字段不报错 |
| R16 | Binance 顶层 `futuresType`、`MARKET_LOT_SIZE` 等未在 schema 列出的字段 | schema 未列，实录存在 | 全部 `#[serde(default)]`/忽略未知字段；只对已核实字段建强类型 |

---

## 5. 官方来源清单（均 2026-12-31 访问）

- Binance USD-M API Reference（Market Data REST）：`https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data`
- Binance USD-M WS Market Streams（Public / Market）：`https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams`、`.../api/ws-streams/market`
- Binance USD-M 指南：`.../products/derivatives-trading-usds-futures/general-info`、`common-definition`、`websocket-market-streams/Connect`、`.../How-to-manage-a-local-order-book-correctly`、`.../Live-Subscribing-Unsubscribing-to-streams`、`.../Important-WebSocket-Change-Notice`
- Binance Spot 对照：`https://github.com/binance/binance-spot-api-docs/blob/master/web-socket-streams.md`
- Hyperliquid：`.../for-developers/api/info-endpoint`、`.../info-endpoint/perpetuals`、`.../websocket`、`.../websocket/subscriptions`、`.../websocket/timeouts-and-heartbeats`、`.../rate-limits-and-user-limits`、`.../notation`、`.../asset-ids`、`.../hyperliquid-improvement-proposals-hips/hip-3-builder-deployed-perpetuals`
