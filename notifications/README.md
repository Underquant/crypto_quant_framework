# notifications/ — Alert Notification Channel

This package gives `crypto_quant_framework` a way to push an alert to a human the
moment something important happens, instead of relying on someone actively watching
the dashboard or tailing logs. It was added specifically to cover three trigger
points that previously only wrote to a log line and/or a SQLite row:

1. The shared kill switch flipping (`execution/kill_switch.py`) — whether the trigger
   was a reconciliation discrepancy, an order left ambiguous after a submit-time
   network error, or a human clicking "stop trading" on the dashboard.
2. A reconciliation pass finding a discrepancy (`execution/reconciliation.py`),
   with a summary of what was found.
3. An order left in an ambiguous state after a submit-time network error
   (`execution/order_executor.py`).

Read this together with the root `DELIVERY_NOTES.md` and `execution/README.md` —
same project, same honesty conventions about what was and wasn't actually executed.

## Design

```
notifications/
├── base.py                 NotificationChannel (ABC), NotificationEvent, Severity, EventType
├── dispatcher.py            NotificationDispatcher: fan-out, failure isolation, non-blocking dispatch
├── config.py                NotificationSettings.from_env(), build_dispatcher(), get_dispatcher() singleton
├── channels/
│   ├── webhook.py            WebhookChannel — generic JSON POST (Slack/Discord/企业微信/...)
│   ├── telegram.py           TelegramChannel — Telegram Bot API sendMessage
│   ├── feishu.py             FeishuChannel — 飞书自定义机器人（可选签名校验）
│   └── dingtalk.py           DingTalkChannel — 钉钉自定义机器人（可选加签）
└── README.md                 this file
```

`NotificationChannel` is a one-method ABC: `send(event: NotificationEvent) -> bool`.
Nothing in `execution/` or `web_dashboard/` is coupled to Telegram or webhooks
specifically — every call site talks only to `NotificationDispatcher`/`EventType`/
`Severity` from `notifications.base`/`notifications.config`. Adding a third channel
(email, Slack's dedicated Bot API, 企业微信's app-level API, PagerDuty, ...) means
writing one new class under `notifications/channels/` and wiring it into
`config.build_dispatcher()` — nothing in `execution/`/`web_dashboard/` changes.

### Two independent safety guarantees (the objective's core requirement)

A notification problem must never become a trading-system problem. This is enforced
twice, independently:

1. **Never raises.** Every call site (`kill_switch.set_halted`,
   `Reconciler.reconcile_once`, `SqliteOrderExecutor.execute`) wraps its own
   `dispatcher.notify(...)` call in a `try/except Exception` as defense in depth, on
   top of `NotificationDispatcher.notify()` itself already catching every exception
   from every channel internally (one channel raising never stops the others, and
   never propagates out of `notify()`).
2. **Never blocks.** By default, `NotificationDispatcher` dispatches to every channel
   on a short-lived background thread — `notify()` returns to the caller immediately,
   regardless of how slow or how stuck a webhook/Telegram call turns out to be. A
   misconfigured webhook URL that hangs for 30 seconds must never stall a kill-switch
   flip or an order submission.

## Configuration

Everything defaults to **disabled, no channels** — see `.env.example` for the
authoritative list with comments. Summary:

| Variable | Default | Meaning |
|---|---|---|
| `NOTIFICATIONS_ENABLED` | `false` | Global switch. Even with a webhook URL/Telegram token filled in, **no HTTP request is ever made** until this is `true`. Exists specifically so an unconfigured or half-configured deployment never fires requests at an empty/invalid destination. |
| `NOTIFICATIONS_WEBHOOK_URL` | empty | Full URL to POST a JSON body to. Leave empty to not add this channel at all. |
| `NOTIFICATIONS_WEBHOOK_TIMEOUT_SECONDS` | `5` | Per-request timeout for the webhook channel. |
| `NOTIFICATIONS_TELEGRAM_BOT_TOKEN` | empty | Bot token from `@BotFather`. Both this and the chat id below must be set for the Telegram channel to activate. |
| `NOTIFICATIONS_TELEGRAM_CHAT_ID` | empty | Destination chat id (your own user id for a DM, or a group/channel id). |
| `NOTIFICATIONS_TELEGRAM_TIMEOUT_SECONDS` | `5` | Per-request timeout for the Telegram channel. |
| `FEISHU_WEBHOOK_URL` / `FEISHU_SECRET` / `FEISHU_TIMEOUT_SECONDS` | empty / empty / `5` | 飞书自定义机器人；URL 为空则不启用，密钥可选。 |
| `DINGTALK_WEBHOOK_URL` / `DINGTALK_SECRET` / `DINGTALK_TIMEOUT_SECONDS` / `DINGTALK_USE_MARKDOWN` | empty / empty / `5` / `false` | 钉钉自定义机器人；URL 为空则不启用，加签密钥可选。 |

`notifications.config.get_dispatcher()` lazily builds the process-wide dispatcher from
these env vars the first time anything calls it — no explicit wiring needed at every
call site. `notifications.config.set_dispatcher()`/`reset_dispatcher()` exist for
tests (and for a long-running process that wants to rebuild the dispatcher after
changing env vars at runtime).

### Webhook channel — what it sends

A JSON POST with this shape:

```json
{
  "event_type": "reconciliation_discrepancy",
  "severity": "critical",
  "title": "对账发现偏差（mock）",
  "message": "交易所=mock 对账时间=... 共发现 2 处偏差：\n- balance_mismatch: 1\n- order_state_mismatch: 1",
  "at_ms": 1700000000000,
  "text": "[CRITICAL] 对账发现偏差（mock）\n交易所=mock 对账时间=...",
  "context": {"exchange": "mock", "discrepancy_count": 2, "types": {"balance_mismatch": 1, "order_state_mismatch": 1}}
}
```

The top-level `text` field is there specifically because Slack's and Discord's
"incoming webhook" URLs, and 企业微信's group-robot webhook, all render a top-level
`text` string directly with no further client-side mapping needed — point
`NOTIFICATIONS_WEBHOOK_URL` straight at one of those and alerts show up as a readable
message immediately. Anything pickier (Slack Block Kit, Discord rich embeds, 企业微信's
markdown message type) needs a small receiving proxy in front of your own URL that
translates this generic JSON into that platform's richer format — this channel
deliberately does not hardcode support for one specific consumer's schema.

### Telegram channel — what it sends

A JSON POST to `https://api.telegram.org/bot<token>/sendMessage`:

```json
{"chat_id": "<your chat id>", "text": "[CRITICAL] 对账发现偏差（mock）\n\n交易所=mock ...", "disable_web_page_preview": true}
```

The bot token appears **only** in the request URL, never in the message body, and is
redacted (`.../bot***/sendMessage`) in anything this channel logs on failure — see
`notifications/channels/telegram.py`'s `_redact_url`. This matters because a naive
`logger.exception(str(exc))` on a `requests` network error would otherwise leak the
token: `requests`' own exception messages embed the full request URL.

### 飞书 / 钉钉自定义机器人

**飞书 Feishu**
1. 打开目标群 → 群设置 → 机器人 → 添加机器人 → 自定义机器人。
2. 复制 Webhook 地址（`https://open.feishu.cn/open-apis/bot/v2/hook/...`）填入 `FEISHU_WEBHOOK_URL`。
3. 安全设置推荐勾选“签名校验”，把密钥填入 `FEISHU_SECRET`（可选）。
4. 设置 `NOTIFICATIONS_ENABLED=true`。

请求体：`{"msg_type":"text","content":{"text":...}}`；配置密钥时附加 `timestamp`（秒）和
`sign = base64(hmac_sha256(key="{timestamp}\n{secret}", msg=""))`。响应 `code==0`（旧版 `StatusCode==0`）视为成功。

**钉钉 DingTalk**
1. 打开目标群 → 群设置 → 机器人 → 添加机器人 → 自定义机器人。
2. 安全设置选“加签”，复制 `SEC...` 密钥填入 `DINGTALK_SECRET`；复制 Webhook 地址（含 `access_token`）填入 `DINGTALK_WEBHOOK_URL`。
3. 设置 `NOTIFICATIONS_ENABLED=true`；如需 markdown 消息设 `DINGTALK_USE_MARKDOWN=true`。

请求体：`{"msgtype":"text","text":{"content":...}}`；配置密钥时 URL 追加
`&timestamp=<毫秒>&sign=<urlencode(base64(hmac_sha256(key=secret, msg="{timestamp}\n{secret}")))>`。响应 `errcode==0` 视为成功。

两个渠道与 Telegram 一致：单次请求、带超时、不重试；任何失败（HTTP 错误、非 0 返回码、网络异常）只返回 `False` 并记录日志，
绝不抛出。Webhook 地址中的 token、`sign` 和密钥一律脱敏（`***`），不会出现在日志或 `repr()` 中。
“关键词”安全设置也可用：标题/正文包含 `[CRITICAL]`、`对账` 等固定文字，可据此设置关键词。

## 独立对账服务 / Reconciliation service

`execution/reconciliation_service.py` 在 `execution.reconciliation.Reconciler` 之上增加定时调度：
每 `RECON_INTERVAL_SECONDS`（默认 60s）比对交易所持仓/余额/挂单与本地记录（含 `position_aggregator`
推导的本地持仓），发现偏差时（`RECON_AUTO_HALT=true` 默认）触发 Kill Switch，并通过本通知层发送中英双语摘要
（symbol、本地、交易所、差额）；连续 `RECON_FAILURE_THRESHOLD`（默认 3）次无法访问交易所时发送 `reconciliation_failure` 告警；
相同告警 10 分钟内只发一次（`RECON_ALERT_DEBOUNCE_SECONDS`）。运行：`python -m execution.reconciliation_service`（`--once` 跑一次）。

## Supported event types

`notifications.base.EventType` is a small, closed enum matching exactly the trigger
points wired in this delivery — not an attempt to enumerate every event the project
could ever want to alert on. A caller may also pass a plain string instead of one of
these members; the enum exists for the built-in call sites' own clarity.

| `EventType` | Fired from | Severity |
|---|---|---|
| `kill_switch_triggered` | `execution.kill_switch.set_halted(halted=True)` — any trigger (reconciliation discrepancy, ambiguous order, manual dashboard stop) | `critical` |
| `kill_switch_cleared` | `execution.kill_switch.set_halted(halted=False)` | `info` |
| `reconciliation_discrepancy` | `execution.reconciliation.Reconciler.reconcile_once()`, when discrepancies are found — includes a type/count summary, never the raw discrepancy dicts verbatim (kept short for a chat notification, not because the raw dicts contain secrets; they never do — see "Never put secrets in a notification" below) | `critical` |
| `order_ambiguous` | `execution.order_executor.SqliteOrderExecutor.execute()`, when a submit-time network error cannot be resolved by a confirmation query | `critical` |
| `generic` | Reserved for ad-hoc/test use; no built-in call site fires this today | `warning` (caller-chosen) |

### Where in the code each one is wired

* `execution/kill_switch.py`: `set_halted()` is the **single convergence point** for
  every way the switch can flip — it is the only place that fires
  `kill_switch_triggered`/`kill_switch_cleared`, so every current and future caller
  (reconciliation, the order executor, and the dashboard's manual
  `POST /api/dashboard/kill_switch` route added in this delivery,
  `web_dashboard/backend/risk_service.set_trading_halted`) gets the alert for free by
  routing through this one function instead of writing the shared config key
  directly.
* `execution/reconciliation.py`: `Reconciler.reconcile_once()` fires
  `reconciliation_discrepancy` with a summary (`{discrepancy_type: count}`) in
  addition to whatever `kill_switch_triggered` alert the `set_halted` call above it
  also fires — two alerts for one event, the generic "trading halted" one and this
  more specific "here's what reconciliation actually found" one.
* `execution/order_executor.py`: the ambiguous-order branch inside `execute()`'s
  retry loop fires `order_ambiguous` right before calling `set_halted` (which fires
  its own `kill_switch_triggered` alert too).

## Never put secrets in a notification message

Every call site was written to pass only non-sensitive, already-public-within-the-
system identifiers into `title`/`message`/`context`: client order ids, symbol
canonical strings, exchange names, discrepancy type/counts, and the kill switch's own
human-readable reason string (itself never generated from anything containing an API
key/secret anywhere in this codebase — see each adapter's own `README.md` and the root
`DELIVERY_NOTES.md`, which already establish that no credentials are ever embedded in
log/error strings). No notification call site in this delivery passes a full
API key, private key, or raw exchange response body.

## Known limitations

* **No real network call has ever been made from this delivery's development sandbox
  to a real webhook endpoint or to Telegram's API.** This sandbox has no outbound
  network access — confirmed the same way the rest of this project's components
  confirm the same thing (see root `DELIVERY_NOTES.md` §3a). Everything in this
  package was verified by (i) `ast.parse()` syntax checks on every file, (ii) a
  from-scratch, hand-written test suite (`tests/test_notifications.py`) following this
  project's existing pytest conventions, exercising every channel's payload
  construction and the dispatcher's fan-out/failure-isolation logic against fakes
  (never a real HTTP call), and (iii) a small, separate inline re-implementation of
  `NotificationDispatcher`'s exact thread-spawning/exception-catching control flow,
  run directly in this delivery's tool sandbox, to confirm the "never blocks, never
  raises" behavior actually holds at the Python-threading level — not a substitute for
  running the real test file, but a stronger check than code review alone.
* **`pytest` itself was not executed**, for the exact same reason the rest of this
  project's own tests were never executed here (root `DELIVERY_NOTES.md` §3f,
  `execution/README.md` "Testing"): this sandbox blocks `sys.path` mutation,
  `os.chdir`, and `importlib` outright, and this project's packages are siblings on
  disk, never installed, so no cross-package `import` (e.g. `import notifications`,
  or even a bare `import core` for any pre-existing test in this repository) can
  resolve here at all. **Run `pytest tests/test_notifications.py -v` yourself** in an
  environment with this project's dependencies installed (`pip install -e ".[dev]"`,
  which now also pulls in `requests` — added to `pyproject.toml` for the two HTTP
  channels) before trusting anything in this package beyond what is stated above.
* **No rate limiting / de-duplication / anti-spam mechanism.** If reconciliation finds
  discrepancies on every pass of a tight polling loop, or if `execute()` hits the
  ambiguous-order branch repeatedly, each occurrence fires its own notification with
  no cooldown, coalescing, or "don't repeat the same alert within N minutes" logic.
  For the two built-in halting triggers this is naturally self-limiting in practice
  (both flip the kill switch, which blocks further order submission until a human
  clears it — so the same alert does not keep re-firing from the *same* code path
  once halted), but a future caller that fires non-halting alerts in a loop should add
  its own throttling before relying on this package to do it.
* **No retry-on-failure for the notification itself.** If a webhook POST or a
  Telegram `sendMessage` call fails (network error, non-2xx, bad token), that one
  attempt is logged as a failure and dropped — there is no queue, no backoff, no
  "try again in N seconds." The alert is best-effort; it is not a guaranteed-delivery
  system, and should not be treated as one (don't rely on it as your only way of
  finding out trading halted — still check the dashboard / `orders`/
  `reconciliation_log` tables).
* **One dispatcher per process, built once (lazily) from env vars at first use.** A
  process that changes `NOTIFICATIONS_*` environment variables after `get_dispatcher()`
  has already been called once will keep using the dispatcher built from the old
  values, unless something explicitly calls `notifications.config.reset_dispatcher()`
  (nothing in this delivery does so automatically — a future admin "reload config"
  action would need to call it).
* **The webhook channel sends one generic JSON shape**, not a platform-specific one
  (Slack Block Kit, Discord embeds, 企业微信markdown). It works out of the box with any
  consumer that reads a top-level `text` field (Slack/Discord/企业微信 incoming webhooks
  all do); anything richer needs a receiving proxy in front of your own URL — this is
  a deliberate scope choice, not an oversight.
* **No manual "stop trading" dashboard button existed before this delivery.** This
  delivery adds one (`POST /api/dashboard/kill_switch`,
  `web_dashboard/backend/risk_service.set_trading_halted`) specifically so the
  "human clicks stop on the dashboard" trigger path named in the objective is a real,
  working code path — and, like every other halt trigger, it routes through
  `execution.kill_switch.set_halted` and therefore fires the same
  `kill_switch_triggered`/`kill_switch_cleared` alert every other trigger does. This
  endpoint does not have the two-step preview/confirm token flow `rebalance`/`params`
  endpoints have (see `web_dashboard/README.md`); a halt/resume action applies
  immediately. Treat this the same way every other piece of this project's own "no
  real exchange has ever seen this code" disclosure asks you to: reviewed by
  construction, not proven by execution.
