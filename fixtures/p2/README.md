# P2 公开行情录制夹具（fixtures/p2）

本目录保存 P2 阶段回放/解析测试用的**真实公开行情**录制结果。

- **全程仅使用公开、免鉴权的行情端点**：没有使用任何 API Key、私钥或签名请求（Binance USD-M 公开 REST / 公开 market-data WebSocket，Hyperliquid 公开 `/info` REST / 公开 WebSocket）。
- **录制 UTC 时间**：`2026-12-31T13:22:57Z`（`recorded_at_utc`）至 `2026-12-31T13:24:50Z`（`completed_at_utc`），即本地时间 2026-12-31 21:22–21:24（UTC+8）。
- **运行命令**：

  ```bash
  uv run python scripts/record_p2_market_fixtures.py
  ```

  脚本可重复运行（每次覆盖 `fixtures/p2/**` 的数据与 `meta.json`），全部文件 UTF-8，`.json` 可用 `python -m json.tool` 解析，`.jsonl` 每行一个 JSON 对象。**不要并发运行两个录制进程**：它们会写同一批文件，导致 `meta.json` 与数据错配。每个交易所目录的 `meta.json` 记录本次录制的精确时间、端点、status、attempts、latency、bytes、error 及全部统计；本次两份 `meta.json` 均为 `error = null`、`errors = []`。

## 1. Binance USD-M WS 路由（重要：2026-04-23 路由迁移）

依据官方文档核查 `docs/p2/EXCHANGE_API_VERIFICATION.md` §1.3：Binance 自 2026-04-23 起，**未带路由的旧 URL（`/stream`、`/ws`）只推送 Public 组数据**。`@depth`/`@bookTicker` 属 Public 组，`@aggTrade`/`@markPrice` 属 Market 组，因此必须分两条连接：

| 连接 | URL | 流 | 事件类型 |
| --- | --- | --- | --- |
| `public` | `wss://fstream.binance.com/public/stream?streams=btcusdt@depth@100ms/btcusdt@bookTicker` | `btcusdt@depth@100ms`、`btcusdt@bookTicker` | `depthUpdate`、`bookTicker` |
| `market` | `wss://fstream.binance.com/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s` | `btcusdt@aggTrade`、`btcusdt@markPrice@1s` | `aggTrade`、`markPriceUpdate` |

- 此前用无路由 `wss://fstream.binance.com/stream?streams=btcusdt@depth@100ms/btcusdt@aggTrade/btcusdt@markPrice@1s` 录到 `aggTrade`/`markPrice` **0 消息**，原因是走了旧路由（旧连接只收 Public 组），**不是流下线或停服**。脚本每次运行都做 8 秒对照探测，结果写入 `binance_usdm/meta.json` 的 `aggTrade_markPrice_probe`：本次 `legacy_unrouted = 0` 条、`market_routed = 112` 条（`aggTrade` 104、`markPriceUpdate` 8），`outcome = legacy_unrouted_silent_market_routed_delivers`，`is_binance_outage = false`。
- **USD-M 官方流清单没有 `<symbol>@trade`**（只有 `@aggTrade`），所以早前版本录的 `btcusdt@trade` 已从脚本与夹具中**移除**；成交数据只使用真实的 `btcusdt@aggTrade`（聚合成交，100ms 聚合），不再有 `trade` 流。
- `ws_stream.jsonl` 每行结构为 `{"recv_ts_ns": <本地接收纳秒>, "source": "public" | "market", "msg": <服务端原始 JSON，未改写>}`：`msg` 保留原始 `{"stream","data"}` 结构未作任何字段改动，`source` 标明由哪条路由连接送达（`depthUpdate`/`bookTicker` 一定来自 `public`，`aggTrade`/`markPriceUpdate` 一定来自 `market`）。两路消息按到达（本地接收）顺序合并追加。

### 本次 `ws_stream.jsonl` 计数（共 2922 条，录制 15.09s）

| 维度 | 计数 |
| --- | --- |
| 按连接 `counts_by_source` | `public` 2723、`market` 199 |
| 按流 `counts_by_stream` | `btcusdt@bookTicker` 2584、`btcusdt@aggTrade` 184、`btcusdt@depth@100ms` 139、`btcusdt@markPrice@1s` 15 |
| 按事件 `counts_by_event_type_e` | `bookTicker` 2584、`aggTrade` 184、`depthUpdate` 139、`markPriceUpdate` 15 |

录制窗口 `2026-12-31T13:23:24.675Z`–`13:23:39.765Z`（15.09s），停止原因：达到最短 15s 且 `depthUpdate` ≥ 20、`aggTrade` ≥ 5、`markPriceUpdate` ≥ 2。`meta.websocket.connections.public/market` 分别记录每条连接的 URL、流清单、`event_count`、`counts_by_stream`、`counts_by_event_type_e`、连接/关闭错误（本次均为空）。

真实字段样例（原文摘录，字段含义见 `docs/p2/EXCHANGE_API_VERIFICATION.md`）：

- `aggTrade`：`e,E,a,s,p,q,nq,f,l,T,m,st`，例 `{"e":"aggTrade","a":3663005302,"s":"BTCUSDT","p":"50940.10","q":"0.020","nq":"0.020","f":8614143600,"l":8614143600,"T":1798723405165,"m":true,"st":1}`
- `markPriceUpdate`（`btcusdt@markPrice@1s`，约 1 条/秒）：`e,E,s,p,ap,P,i,r,T,st`，`T` 为**下次资金费时间**而非成交时间，例 `{"e":"markPriceUpdate","p":"50940.41621705","ap":"50940.41621705","P":"50976.60672930","i":"50954.38953488","r":"0.00010000","T":1798732800000,"st":1}`
- `depthUpdate`：`e,E,T,s,ps,U,u,pu,b,a,st`（`b`/`a` 为绝对量，0=删档）
- `bookTicker`：`e,u,s,ps,b,B,a,A,T,E,st`

> `bookTicker` 频率极高（本次 2584 条 / 15s，占全部 88%）。如后续嫌体积大可把 `BINANCE_PUBLIC_STREAMS` 收窄为仅 `btcusdt@depth@100ms`，但需同步更新本 README 与 `meta.json`；当前保留它是为了同时提供真实最优买卖价。

## 2. Binance 订单簿快照对齐（mid-stream 抓取，可严格回放）

`rest_depth_BTCUSDT.json` **不再**在 WS 之前抓取。脚本先打开 `/public` 连接并缓冲 `depthUpdate`，在收到第 2 条 `depthUpdate` 后（本次 `captured_at_utc = 2026-12-31T13:23:25.128Z`，窗口内）再请求 `GET /fapi/v1/depth?symbol=BTCUSDT&limit=1000`，随后继续录制；录制期间实时校验官方规则，不满足则**边录边重抓快照**（最多 3 次）：

- USD-M 官方规则（§1.4）：丢弃 `u < lastUpdateId` 的事件；首个处理事件须满足 `U <= lastUpdateId <= u`；之后每条事件 `pu == 上一条 u`，否则重新取快照。
- 本脚本实际采用的更保守规则：丢弃 `u <= lastUpdateId`（同时满足 Spot 写法），并要求首个保留事件 `U <= lastUpdateId < u`。

本次结果（`meta.websocket.sync_alignment`，并已独立复算一致）：

| 项 | 值 |
| --- | --- |
| `snapshot_last_update_id` | `12593338839746` |
| `snapshot_attempts` / `snapshot_fetch_failures` | 1 / 0（`refetch_reasons = []`） |
| `snapshot_captured_after_depth_events` | 2 |
| `depth_events_total` | 139 |
| 丢弃 `u <= lastUpdateId` | 9 |
| 保留 `u > lastUpdateId` | 130 |
| 首个保留事件 `{U,u,pu}` | `{12593338839420, 12593338847487, 12593338839394}` |
| `U <= lastUpdateId <= u` / `U <= lastUpdateId < u` / `U <= lastUpdateId+1 <= u` | 全部 `true` |
| `accepted`（`U<=L<u` 且实时校验） | `true` |
| `pu` 链连续（`pu == 上一条 u`） | `true`（129/129 对相邻事件） |
| `u` 严格递增 | `true` |

即：回放时可真实走通“丢旧事件 → 首个保留事件覆盖 `lastUpdateId` → 后续 `pu` 链续接”，直接产出真实 `OrderBookSnapshot` + 全部 Applied delta，无需用首条事件 `U-1` 重定基线，也不应触发“快照过旧 → ResyncRequired”。注意 `U` 与上一条 `u` 之间不要求连续（USD-M 的连续性键是 `pu`；本次相邻事件 `U != prev u + 1`，但 `pu == prev u` 129/129 成立）。

## 3. 文件清单

### Binance USD-M Futures（`fixtures/p2/binance_usdm/`）

| 文件 | 来源端点 | 用途 |
| --- | --- | --- |
| `rest_exchange_info.json` | `GET https://fapi.binance.com/fapi/v1/exchangeInfo` | 交易规则（symbols、filters、精度、rateLimits 等），全量 983 symbols 未裁剪 |
| `rest_depth_BTCUSDT.json` | `GET https://fapi.binance.com/fapi/v1/depth?symbol=BTCUSDT&limit=1000`（在 WS 录制中途抓取） | 本地订单簿快照（`lastUpdateId=12593338839746`，bids/asks 各 1000 档），与 `ws_stream.jsonl` 的 `depthUpdate`（`U/u/pu`）严格对齐 |
| `rest_premium_index_BTCUSDT.json` | `GET https://fapi.binance.com/fapi/v1/premiumIndex?symbol=BTCUSDT` | 标记价格、指数价格、资金费率、下次资金费时间（本次 `markPrice=50954.6`、`indexPrice=50967.25488372`、`lastFundingRate=0.0001`、`nextFundingTime=1798732800000`） |
| `rest_funding_rate_BTCUSDT.json` | `GET https://fapi.binance.com/fapi/v1/fundingRate?symbol=BTCUSDT&limit=10` | 最近 10 条历史资金费率（`fundingTime/fundingRate/markPrice/rateType`） |
| `rest_open_interest_BTCUSDT.json` | `GET https://fapi.binance.com/fapi/v1/openInterest?symbol=BTCUSDT` | 未平仓合约量（本次 `122812.791`） |
| `ws_stream.jsonl` | public 与 market 两条路由 WS 连接合并（见 §1） | 2922 条原始消息，逐行 `{"recv_ts_ns","source","msg"}` |
| `meta.json` | — | 本次元数据：`rest`、`websocket`（含 `connections`、`counts_by_source`、`sync_alignment`）、`aggTrade_markPrice_probe` |

`meta.rest` 各条本次均为 `status=200`、`attempts=1`、`error=null`：`exchange_info` 1.657s / 1,225,002 B、`depth` 0.449s / 42,093 B、`premium_index` 0.114s / 231 B、`funding_rate` 0.116s / 1,261 B、`open_interest` 0.120s / 69 B。

### Hyperliquid（`fixtures/p2/hyperliquid/`）

| 文件 | 来源端点 | 用途 |
| --- | --- | --- |
| `rest_meta.json` | `POST https://api.hyperliquid.xyz/info` body `{"type":"meta"}` | 永续合约元数据（`universe` 235 个币种、`marginTables` 等），全量原样 |
| `rest_meta_and_asset_ctxs.json` | `POST https://api.hyperliquid.xyz/info` body `{"type":"metaAndAssetCtxs"}` | 元数据 + 各币种实时上下文（`funding/openInterest/oraclePx/markPx/midPx/...`），全量 235 条，`ctxs[i]` 对应 `universe[i]`（BTC=0、ETH=1） |
| `rest_l2book_BTC.json` | `POST https://api.hyperliquid.xyz/info` body `{"type":"l2Book","coin":"BTC"}` | BTC L2 订单簿快照（`levels[0]` bids、`levels[1]` asks，各 20 档，档位 `{px,sz,n}`，价格字符串，`time` 为毫秒整数，本次 `time=1798723380156`） |
| `ws_l2book_trades_ctx.jsonl` | `wss://api.hyperliquid.xyz/ws` | 原始 WS 消息，逐行 `{"recv_ts_ns": <本地接收纳秒>, "msg": <服务端原始 JSON，未改写>}` |
| `meta.json` | — | 本次元数据（`rest`、`websocket` 订阅信封、`counts_by_channel`） |

本次 `ws_l2book_trades_ctx.jsonl` 共 103 条（录制 `13:24:05.078Z`–`13:24:50.080Z`，45.001s，到达 45s 上限）：`subscriptionResponse` 3、`l2Book` 3（全量快照 `data:{coin,time,levels}`，`levels` 为 `[bids, asks]`，各 20 档）、`trades` 51（`data` 为数组，每项 `coin,side("A"/"B"),px,sz,time,hash,tid,users`）、`activeAssetCtx` 45（`data:{coin,ctx:{funding,openInterest,prevDayPx,dayNtlVlm,premium,oraclePx,markPx,midPx,impactPxs,dayBaseVlm}}`）、`pong` 1；无 `error` 通道消息，`error=null`。`l2Book` 官方按块推送（约 0.5s 一次但仅在有变化/出块时），本次 45s 内仅 3 次，属行情平静时的正常稀疏推送，因此按 45s 上限停止而非达到 10 条目标。

`meta.rest` 各条本次均为 `status=200`、`attempts=1`、`error=null`：`meta` 0.707s / 17,725 B（235 coins）、`meta_and_asset_ctxs` 0.237s / 72,260 B（235 ctxs）、`l2book_BTC` 0.185s / 1,577 B（bids/asks 各 20）。

## 4. 裁剪说明

- **`rest_exchange_info.json` 全量保留、未裁剪**：原始响应 1,225,002 字节 ≤ 脚本 2 MiB 阈值，`symbols` 总数 **983**（保存 983），`meta.rest.exchange_info.trimmed = false`。脚本仅在响应超过 2 MiB 时才会裁剪为 `BTCUSDT/ETHUSDT/SOLUSDT` 并生成 `rest_exchange_info.raw_count.json`；本次未触发，目录中也不存在该文件。
- Hyperliquid `rest_meta.json`（`universe` 235）与 `rest_meta_and_asset_ctxs.json`（`universe` 235 / `ctxs` 235）同样**全量原样保留**，未裁剪。
- REST 响应均按服务端返回原样写入（仅格式化缩进），未改写字段值；`ws_stream.jsonl` 与 `ws_l2book_trades_ctx.jsonl` 的 `msg` 为服务端原始 JSON，未改写任何字段、未丢弃任何消息。

## 5. Hyperliquid WS 订阅信封修正

更早一次录制把订阅消息裸发为 `{"type":"l2Book","coin":"BTC"}`，服务端对每条都返回 `{"channel":"error","data":"Error parsing JSON into valid websocket request: ..."}`，没有任何真实行情。正确格式必须带 `method: "subscribe"` 信封：

```json
{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC"}}
```

本次脚本对 `l2Book`、`trades`、`activeAssetCtx` 三个订阅均使用该信封（另发送 `{"method":"ping"}`），实测收到 `subscriptionResponse`、`l2Book`、`trades`、`activeAssetCtx`、`pong`，`meta.websocket.error = null`。脚本对 `channel == "error"` 的消息会显式报错并写入 `meta.json`，防止静默录到错误消息。`l2Book` 每条都是全量快照（直接整体替换本地簿，无增量、无序列号）；`l2` 频道（snapshot+diff）本夹具未使用。

## 6. 失败处理、延迟与稳定性

- REST 单次请求实测延迟约 **0.1–6 秒**（本次全部 0.11–1.66s；其他批次曾观察到 exchangeInfo ≈5.5s、Hyperliquid `meta` ≈5.8s），脚本设置 20s 超时、最多 3 次重试（4xx 非 429 不重试），本次全部一次成功（`attempts = 1`）。
- 若某 REST 请求重试后仍失败，脚本不会生成/保留假文件：删除该文件名下的旧版本并在 `meta.rest.<name>` 记录 `status/attempts/latency_seconds/response_bytes/error`（`fixture_file: null`、`stale_file_removed` 表示是否清理了旧文件），同时整体 `error` 非空、退出码为 1。WS 同理：若本次未收到任何消息则不保留旧 `.jsonl`。
- 若 `/market` 路由实测 0 条 `aggTrade`/`markPriceUpdate`，或深度快照 3 次尝试后仍不满足对齐规则，脚本会在 `meta.websocket` 中记录 `missing_expected_event_types` / `sync_alignment.accepted=false`，把 `error` 置为非空并返回退出码 1（数据文件仍保留以备排查）。
- 录制窗口：Binance 至少 15 秒且 `depthUpdate` ≥ 20、`aggTrade` ≥ 5、`markPriceUpdate` ≥ 2（本次 15.09s 停），上限 45 秒；Hyperliquid 至少 15 秒且 `l2Book` ≥ 10（本次跑满 45s 上限）。`meta.websocket.elapsed_seconds` 为关闭连接前的实际录制窗口。

## 7. 本次录制结果摘要（2026-12-31T13:22:57Z–13:24:50Z）

| 项目 | 结果 |
| --- | --- |
| Binance REST `exchange_info` | 200，1,225,002 B，1.657s，983 symbols，未裁剪 |
| Binance REST `depth`（mid-stream） | 200，42,093 B，0.449s，bids/asks 各 1000，`lastUpdateId=12593338839746` |
| Binance REST `premium_index` | 200，231 B，0.114s |
| Binance REST `funding_rate` | 200，1,261 B，0.116s，10 条 |
| Binance REST `open_interest` | 200，69 B，0.120s |
| Binance WS 探测（legacy 无路由 vs `/market`） | 0 条 vs 112 条（aggTrade 104 + markPriceUpdate 8）/ 8s |
| Binance WS 录制（public + market） | 2922 条，15.09s，`bookTicker` 2584 / `aggTrade` 184 / `depthUpdate` 139 / `markPriceUpdate` 15，`error=null` |
| Binance 深度对齐 | 丢弃 9、保留 130，`U<=L<=u` 与 `pu` 链均成立，1 次快照成功 |
| Hyperliquid REST `meta` | 200，17,725 B，0.707s，235 coins |
| Hyperliquid REST `metaAndAssetCtxs` | 200，72,260 B，0.237s，235 ctxs |
| Hyperliquid REST `l2Book` | 200，1,577 B，0.185s，bids/asks 各 20 |
| Hyperliquid WS 录制 | 103 条，45.001s，`subscriptionResponse` 3 / `l2Book` 3 / `trades` 51 / `activeAssetCtx` 45 / `pong` 1，`error=null` |

文件大小（字节，本次）：`binance_usdm/meta.json` 12650、`rest_depth_BTCUSDT.json` 90121、`rest_exchange_info.json` 2005418、`rest_funding_rate_BTCUSDT.json` 1623、`rest_open_interest_BTCUSDT.json` 83、`rest_premium_index_BTCUSDT.json` 265、`ws_stream.jsonl` 1004346；`hyperliquid/meta.json` 3380、`rest_l2book_BTC.json` 3374、`rest_meta.json` 29277、`rest_meta_and_asset_ctxs.json` 112593、`ws_l2book_trades_ctx.jsonl` 78811。（文件大小随每次重录变化，以实际文件与各自 `meta.json` 为准。）

## 8. 已知限制与后续 TODO

- `btcusdt@markPrice@1s` 在 15s 窗口内仅约 15 条、`l2Book` 45s 内仅 3 条，样本量偏小但字段形态真实；如测试需要更多样本可调大 `WS_MIN_RECORD_SECONDS` 后重录。
- 若后续要覆盖 `!markPrice@arr@1s`（全市场标记价格数组，Market 组）、`@depth@500ms`、`@forceOrder` 等流，需按 §1 路由归属加入对应连接（Market 组放 `/market`，Public 组放 `/public`），并同步更新 README 与 `meta.json`。
- 重录任何一次后请同步核对 `meta.json` 与 `.jsonl` 实际行数/计数一致（脚本已自动记录，勿在录制期间并发运行）。
