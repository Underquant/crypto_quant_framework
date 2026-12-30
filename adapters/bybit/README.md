# Bybit V5 adapter (Spot + USDT-margined Linear Perpetual)

Implements `exchange_interface.trading_interface.TradingInterface` and
`exchange_interface.market_data_interface.MarketDataInterface` for
Bybit's unified V5 API, covering both `category=spot` and
`category=linear`. Testnet (`api-testnet.bybit.com` /
`stream-testnet.bybit.com`) is the default target for every class in
this package.

## 1. Configuring credentials / testnet vs. mainnet

Credentials are read **only** from environment variables. Nothing in
this package hardcodes an API key, secret, or sample credential.

| Variable | Purpose | Default |
|---|---|---|
| `BYBIT_API_KEY` | Testnet or mainnet API key | *(none — required for any authenticated call)* |
| `BYBIT_API_SECRET` | API secret | *(none — required for any authenticated call)* |
| `BYBIT_TESTNET` | `"true"`/`"1"`/`"yes"` selects `api-testnet.bybit.com` | `true` |
| `BYBIT_USE_MAINNET` | Must **also** be `"true"` for mainnet to take effect | `false` |
| `BYBIT_RECV_WINDOW_MS` | `recv_window` sent with every signed request | `5000` |

Mainnet requires setting **both** `BYBIT_TESTNET=false` **and**
`BYBIT_USE_MAINNET=true` — a single flag is deliberately not enough, so
a missing or forgotten environment variable can never silently point
this adapter at real funds. See `config.py`.

To get a testnet API key: create an account at
`https://testnet.bybit.com`, generate a key under API Management with
**Unified Trading** permissions (read + trade), and fund the testnet
wallet from Bybit's testnet faucet. Never commit a key/secret to source
control or logs — `BybitHmacAuth.identity()` only ever exposes the last
6 characters of the key, for log correlation.

```bash
export BYBIT_API_KEY="..."
export BYBIT_API_SECRET="..."
export BYBIT_TESTNET=true   # default; explicit here for clarity
```

## 2. What this adapter implements

| File | Responsibility |
|---|---|
| `config.py` | Env-driven testnet/mainnet base-URL selection, double-confirmation mainnet switch. |
| `auth.py` | `BybitHmacAuth` (REST HMAC-SHA256 signing + WS private-channel auth args), `BybitPublicAuth` (no-op, for public-only sessions). |
| `errors.py` | Bybit `retCode`/HTTP-status -> unified `exchange_interface.errors.*` mapping. |
| `symbols.py` | `core.Symbol` <-> Bybit native symbol + `category` mapping. |
| `rest_client.py` | Signs/sends/error-maps every REST call; shared by trading and market-data adapters. |
| `ws_client.py` | Generic reconnecting websocket client: heartbeat ping/pong, exponential-backoff reconnect, subscription replay, private-channel auth. |
| `instruments.py` | `/v5/market/instruments-info` -> `core.contract.ContractSpec`. |
| `market_data.py` | `BybitSpotMarketData` / `BybitLinearMarketData` (`MarketDataInterface`): kline/publicTrade/orderbook/tickers(funding) subscriptions. |
| `trading.py` | `BybitSpotTrading` / `BybitLinearTrading` (`TradingInterface`): orders, positions, balances, leverage, margin mode. |

Capability coverage:

* **Spot**: market/limit order placement, cancel, get order (open +
  history), get open orders, get balances (Unified Trading Account),
  get trading rules. `set_leverage`/`set_margin_mode` are the
  `TradingInterface` default no-ops (Bybit spot has neither).
* **Linear perpetual**: everything above, plus `get_positions`,
  `set_leverage` (`/v5/position/set-leverage`), `set_margin_mode`
  (`/v5/position/switch-isolated`), and `reduceOnly` order support.
* **Market data (both)**: REST trading-rules lookup, WS kline,
  `publicTrade` (tick), `orderbook` (configurable depth, snapshot/delta
  flag preserved on `OrderBookSnapshot.is_snapshot`).
* **Market data (linear only)**: funding rate via the `tickers` stream
  (Bybit has no standalone funding-push topic — see §3).
* **Transport**: reconnecting websocket with client-initiated
  ping/pong heartbeat (~20s) and exponential backoff; private-channel
  websocket authentication (`{"op":"auth"}` with the WS-specific HMAC
  signature) is implemented in `ws_client.py`/`auth.py` but not wired
  into a private order-update stream in `trading.py` — polling via
  `get_order()`/`get_open_orders()` is the only way this adapter learns
  about fills today (see §3).

## 3. Known limitations / deviations from the unified contract

* **Order fills are not pushed.** `place_order()`/`cancel_order()`
  return the order as accepted/canceled by the matching engine, not as
  filled — Bybit's REST responses for these calls do not include fill
  state. Callers must poll `get_order()` or `get_open_orders()` to learn
  about (partial) fills. The private websocket order-update stream
  (`wss://.../v5/private`, topic `order`) is architecturally supported by
  `ws_client.py` (including auth) but no adapter method currently
  subscribes to it and feeds fills back into the locally cached `Order`
  objects — this is the natural next increment, not implemented here.
* **One-way position mode only (linear).** `BybitLinearTrading` always
  submits `positionIdx=0`. Bybit's unified account also supports hedge
  mode (`positionIdx` 1/2 for separate long/short legs); this adapter
  does not support it. If the target account is switched to hedge mode
  (via `/v5/position/switch-mode`, exposed as
  `BybitRestClient.switch_position_mode` but not called automatically),
  every order placed through this adapter will be rejected with a Bybit
  parameter error.
* **Unified Trading Account balance is pooled.** `get_balances()` reads
  `accountType=UNIFIED`, which is Bybit's single pooled collateral wallet
  across spot and derivatives — both `BybitSpotTrading.get_balances()`
  and `BybitLinearTrading.get_balances()` return the *same* numbers.
  There is no separate "spot-only" or "perp-only" balance view on a
  Unified Trading Account; callers that need per-market accounting must
  derive it themselves from trades/positions.
* **`ContractSpec.perpetual.maintenance_margin_rate` /
  `liquidation_fee_rate` are placeholders**, not a live read. Bybit
  exposes real values on the separate, position-size-tiered
  `/v5/market/risk-limit` endpoint, which this adapter does not call.
  Do not use these two fields for real liquidation-distance math without
  wiring up risk-limit lookups first (`instruments.py` has the exact
  flag).
* **Client-order-id idempotency is process-local.** `place_order()`
  returns the cached `Order` for a repeated `client_order_id` only
  within one adapter instance's lifetime (an in-memory dict), mirroring
  the mock adapter's contract test. It does **not** persist across
  process restarts. Bybit's own server-side `orderLinkId` deduplication
  is a secondary backstop whose exact behavior on a duplicate ID for an
  **already-terminal** order was not verified against a live account in
  this environment (no network egress — see §4) and should be confirmed
  against a real testnet account before relying on it for retry-safety
  guarantees beyond one process's lifetime.
* **Funding events are predictions, not settlements.** Bybit's V5 API
  has no push topic for "funding just settled" on linear perpetuals; the
  `tickers` stream carries the current/upcoming `fundingRate` on every
  tick. `subscribe_funding()` subscribes to that stream and
  `normalize_funding()` always sets `is_settled=False`. An accurate
  settlement history would require polling
  `/v5/market/funding/history` separately (not implemented).
* **`get_trading_rules` on `market_data.py` is a convenience, not part
  of `MarketDataInterface`.** The formal interface method lives on
  `trading.py`; both call the same `instruments.fetch_contract_spec()`
  helper so there is one source of truth.

## 4. Testing status — read before trusting this adapter

* **Unit tests** (`tests/adapters/bybit/test_auth_signature.py`,
  `test_error_mapping.py`, `test_request_serialization.py`) run with
  zero network access and assert: the exact HMAC-SHA256 signing string
  Bybit expects (both REST and WS auth schemes), the `retCode` ->
  unified-exception table, and request-parameter construction (spot vs.
  linear `category`, `positionIdx`, `reduceOnly`, price/qty
  serialization).
* **Contract tests** (`test_bybit_contract.py`) mirror
  `tests/test_mock_adapter_contract.py`'s structure against a hand-rolled
  in-memory `FakeBybitRest` double (same method surface as
  `BybitRestClient`, no real network) — covering idempotent order
  placement, `InvalidSymbolError`/`OrderNotFoundError` paths, the order
  status-mapping table end to end, position/balance field mapping, and
  the `set_leverage` "not modified" (110043) swallow behavior.
* **Real testnet connectivity** (`test_testnet_connectivity.py`) was
  **attempted but could not be verified successfully from this
  development environment.** A direct HTTPS probe to
  `https://api-testnet.bybit.com/v5/market/instruments-info` from this
  sandbox returned **HTTP 403 Forbidden** at the transport layer (the
  TCP/TLS connection succeeded — this is not a DNS/connection failure —
  but Bybit's edge rejected the request before returning a normal `retCode`
  JSON body, consistent with a cloud/datacenter-IP-based block on
  Bybit's side rather than a bug in this adapter's request construction).
  **This means the REST signing/parsing path has NOT been validated
  against a live Bybit response in this task**, only against the unit
  and contract tests above. The test file is written to self-skip (not
  silently pass) when the network is unreachable, and to run real
  assertions when it is — re-run
  `pytest tests/adapters/bybit/test_testnet_connectivity.py -v` from an
  environment with normal outbound internet access (a developer laptop,
  CI runner, or EC2 instance, not this sandbox) to get a real signal
  before trusting this adapter beyond testnet dry-runs.
* This package's own sandboxed tool environment also does not have
  `pytest`/`aiohttp`/`websockets` importable outside the project's own
  virtualenv, so the test suite above has been **reviewed line-by-line
  but not executed** in this session. Run `pytest tests/ -v` and
  `mypy .` in a real environment with the project's `dev` extras
  installed (`pip install -e ".[dev]"` / `uv sync --extra dev`) before
  merging.

## 5. Highest-risk areas for human review

1. **Order status mapping** (`trading.py`, `_STATUS_MAP`) — written from
   documentation, not verified against a live order lifecycle trace. A
   wrong mapping here means the execution layer can believe a filled
   order is still open, or a resting order is dead.
2. **Signature construction** (`auth.py`, `canonical_payload`) — the
   signed string and the transmitted string must stay byte-identical;
   this was unit-tested against a manual HMAC reimplementation but never
   against Bybit's own server due to the network block in §4.
3. **`retCode` table** (`errors.py`, `RET_CODE_MAP`) — a best-effort
   transcription from documentation at the time of writing; Bybit
   renumbers/adds codes between API revisions, so this should be diffed
   against the live error-code reference before production use.
4. **One-way-mode-only position handling** (`trading.py`,
   `BybitLinearTrading`) — will silently fail (Bybit rejects the order)
   if the target account is ever switched to hedge mode.
