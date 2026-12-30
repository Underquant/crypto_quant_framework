# Binance Adapter (`adapters/binance/`)

Implements `exchange_interface.auth.AuthStrategy`, `MarketDataInterface`,
and `TradingInterface` for **Binance Spot** and **Binance USDT-M Linear
Perpetual Futures**. Defaults to the public testnets; mainnet requires an
explicit double-confirmation env var (see below).

## 1. Configuration

All credentials come from environment variables -- **never hardcode a key
or secret** anywhere in this package or its tests.

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `BINANCE_API_KEY` | For any authenticated call | — | API key |
| `BINANCE_API_SECRET` | For any authenticated call | — | API secret, used for HMAC-SHA256 signing |
| `BINANCE_TESTNET` | No | `true` | `false` is the first of two switches needed to reach mainnet |
| `BINANCE_USE_MAINNET` | No | `false` | Must ALSO be `true` for mainnet base URLs to be used. `BINANCE_TESTNET=false` alone still resolves to testnet. |
| `BINANCE_RECV_WINDOW_MS` | No | `5000` | `recvWindow` sent with every signed request |

Get testnet keys at:
* Spot: https://testnet.binance.vision (GitHub-login based onboarding)
* Futures: https://testnet.binancefuture.com (separate account/keys from spot testnet)

```bash
export BINANCE_API_KEY="..."
export BINANCE_API_SECRET="..."
export BINANCE_TESTNET=true   # default; explicit for clarity
```

To go to mainnet (do this deliberately, never by default):

```bash
export BINANCE_TESTNET=false
export BINANCE_USE_MAINNET=true
```

## 2. File layout

| File | Responsibility |
|---|---|
| `config.py` | Env-var driven `BinanceConfig`; testnet/mainnet base URLs for both markets |
| `auth.py` | `BinanceHmacAuth` (HMAC-SHA256, `AuthStrategy` subclass) + `BinanceUnsignedAuth` for public-only use |
| `errors.py` | `map_binance_error`: Binance code/HTTP status -> unified `exchange_interface.errors.*` |
| `symbols.py` | `SymbolMapper`: native Binance symbol spelling <-> `core.symbol.Symbol`, driven by `exchangeInfo` |
| `rest_client.py` | Shared signed/unsigned REST transport (`aiohttp`), clock-skew resync, error mapping at the boundary |
| `ws_client.py` | Shared combined-stream WebSocket client: reconnect w/ backoff, ping/pong, listenKey keepalive hook |
| `listen_key.py` | Create/keepalive/close `listenKey` for user-data streams (spot + futures) |
| `instrument_info.py` | Parses `exchangeInfo` `filters` into `core.contract.ContractSpec` |
| `order_mapping.py` | Order wire format <-> `core.order.Order`, incl. the Binance status -> `OrderStatus` mapping |
| `spot_market_data.py` | `BinanceSpotMarketDataAdapter(MarketDataInterface)` |
| `spot_trading.py` | `BinanceSpotTradingAdapter(TradingInterface)` |
| `futures_market_data.py` | `BinanceFuturesMarketDataAdapter(MarketDataInterface)` |
| `futures_trading.py` | `BinanceFuturesTradingAdapter(TradingInterface)` |

## 3. Capability coverage

| Capability | Spot | Futures |
|---|---|---|
| Market/limit order placement | ✅ | ✅ |
| Cancel order | ✅ | ✅ |
| Query order / open orders | ✅ | ✅ |
| Query balances | ✅ (`/api/v3/account`) | ✅ (`/fapi/v2/balance`) |
| Query positions | N/A (returns `[]`, by contract) | ✅ (`/fapi/v2/positionRisk`) |
| Query trading rules (`get_trading_rules`) | ✅ (`exchangeInfo` filters) | ✅ (`exchangeInfo` filters) |
| `set_leverage` | no-op (base class default; meaningless for spot) | ✅ (`POST /fapi/v1/leverage`) |
| `set_margin_mode` | no-op (base class default) | ✅ (`POST /fapi/v1/marginType`, treats "-4046 no need to change" as success) |
| Candle (kline) streaming | ✅ (`@kline_<interval>`) | ✅ (`@kline_<interval>`) |
| Trade/tick streaming | ✅ (`@trade`) | ✅ (`@aggTrade`) |
| Order book snapshot streaming | ✅ (`@depth<5\|10\|20>@100ms`) | ✅ (`@depth<5\|10\|20>@100ms`) |
| Funding rate streaming | N/A, raises `InvalidSymbolError` | ✅ (`@markPrice@1s`) |
| WS reconnect with backoff | ✅ (shared `ws_client.py`) | ✅ |
| listenKey create/keepalive/close | ✅ helper in `listen_key.py` | ✅ helper in `listen_key.py` |
| Idempotent `place_order` on `client_order_id` | ✅ (local cache; Binance also rejects dup IDs itself) | ✅ |

## 4. Known limitations / deviations from the unified contract

1. **Futures `ContractSpec.perpetual` liquidation/margin fields are
   placeholders.** `maintenance_margin_rate` and `liquidation_fee_rate`
   are NOT available from `/fapi/v1/exchangeInfo` -- Binance exposes
   those only via the separate, tiered `GET /fapi/v1/leverageBracket`
   endpoint (maintenance margin rate varies by notional bracket, not a
   single number per symbol). This adapter fills in conservative
   constants (`0.004` / `0.0075`) and documents this in
   `instrument_info.build_futures_contract_spec`'s docstring. **Do not
   use these placeholder values for real liquidation-distance risk
   calculations** -- fetch `leverageBracket` directly for that.
2. **`max_leverage` in `PerpetualDetails` is a flat `125` placeholder**,
   not the actual per-symbol/per-tier cap (also only available from
   `leverageBracket`).
3. **Order status mapping loses information for two Binance-only states**
   (`PENDING_CANCEL`, `EXPIRED_IN_MATCH`) because `core.order.OrderStatus`
   has no equivalent slots. See the detailed risk note in
   `order_mapping.py`'s module docstring -- **this is the single area of
   this adapter most worth a human second look before any live capital is
   routed through it**, because getting it wrong either prematurely
   treats a live order as dead, or the reverse.
4. **`Position.realized_pnl` and `Position.unrealized_funding` are always
   `None`/`0`** for futures -- `GET /fapi/v2/positionRisk` does not report
   either; computing them correctly requires reconciling the income
   history endpoint (`GET /fapi/v1/income`), which is out of scope here.
5. **No order book diff/incremental maintenance.** `subscribe_orderbook`
   only wires up Binance's partial-depth stream (`@depth<N>@100ms`),
   which already carries top-N snapshots Binance maintains server-side.
   The full best-practice incremental-diff + REST-snapshot reconciliation
   flow Binance documents for depth >20 is not implemented; this adapter
   only supports depths 5/10/20 (rounds any requested `depth` to the
   nearest of those three).
6. **Symbol base/quote split requires `exchangeInfo`.** `SymbolMapper`
   has a heuristic suffix-matching fallback (`symbols._heuristic_split`)
   for use before `exchangeInfo` has loaded, but every adapter method
   calls `_ensure_symbols_loaded()`/`_load_exchange_info()` first in
   practice, so the heuristic path is a safety net for tests only, not a
   normal runtime path.
7. **No rate-limit weight tracking.** Binance enforces both
   request-count and "weight" based limits with response headers
   (`X-MBX-USED-WEIGHT-*`); this adapter maps a 429/418 response to
   `RateLimitError` reactively but does not proactively throttle based on
   those headers. A production deployment placing high call volumes
   should add client-side weight budgeting on top of this adapter.
8. **WebSocket order-book/trade/kline reconnection resubscribes all
   streams by reconnecting the combined-stream URL** (Binance combined
   streams are selected entirely by the connection URL's `streams=`
   query) -- there is no concept of "silently resuming a dropped
   subscription" to preserve, so a reconnect is always a fresh
   subscription to the same stream set, which may miss messages that
   would have arrived during the gap. Order-book consumers that need
   gap-free sequences should check `OrderBookSnapshot.sequence`
   (`lastUpdateId`) against their last-seen value after any reconnect and
   re-request a fresh REST snapshot if there's a gap -- this adapter
   surfaces the reconnect via `ConnectionState.RECONNECTING` /
   `CONNECTED` callbacks but does not auto-detect or backfill the gap
   itself.
9. **`-2010` disambiguation between "insufficient balance" and other
   order-rejection reasons (e.g. filter failures, self-trade prevention)
   is message-text based** (see `errors.py`'s `_DASH_2010_BALANCE_HINTS`)
   because Binance overloads one error code for both. This is a
   best-effort heuristic, not a guarantee -- if Binance changes its
   English error message wording, this will misclassify until updated.
10. **No margin/cross-collateral spot trading** (Binance Margin / Cross
    Margin / Isolated Margin APIs are separate endpoint families from
    plain Spot) -- out of scope per the task (Spot + USDT-M perpetual
    only).

## 5. Testing

See `tests/adapters/binance/`:

* `test_auth_signature.py` -- HMAC-SHA256 signing correctness, verified
  against **Binance's own published documentation example**
  (`LTCBTC`/`c8db5682...` test vector), no network required.
* `test_error_mapping.py` -- every documented Binance error code maps to
  the expected unified exception type, no network required.
* `test_request_serialization.py` -- order param serialization, symbol
  mapping, order-status state-machine mapping (including the
  `PENDING_CANCEL`/unknown-status edge cases), and `exchangeInfo` filter
  parsing. No network required.
* `test_binance_contract.py` -- contract-shape tests mirroring
  `tests/test_mock_adapter_contract.py`, with `BinanceRestClient.request`
  monkeypatched to canned responses (no real network).
* `test_testnet_connectivity.py` -- **the only test file that makes a
  real network call.** Read-only, unauthenticated (`exchangeInfo`,
  `klines`) requests against `testnet.binance.vision` and
  `testnet.binancefuture.com`. If the sandbox/CI environment has no
  outbound internet access, these tests **skip** (not silently pass) and
  report the connection error as the skip reason -- see the development
  session's final report for whether this actually reached the testnets.

Run with:

```bash
pytest tests/adapters/binance/ -v
```

## 6. Security notes

* No API key/secret is ever hardcoded in this package or its tests --
  `test_auth_signature.py` uses only Binance's own publicly-documented
  example credentials (`NhqPtmdSJYdKjVHjA7PZj4Mge3R5YNiP1e3UZjInClVN65XAbvqqM6A7H5fATj0j`
  / `vmPUZE6mv9SD5VNHk4HlWFsOr6aKE2zvsw0MuIgwCIPy6utIco14y7Ju91duEh8A`),
  not a real account's credentials.
* `AuthStrategy.identity()` never returns the full API key or secret,
  only a 6-character key suffix, safe for logs.
* Mainnet requires two independent environment variables
  (`BINANCE_TESTNET=false` AND `BINANCE_USE_MAINNET=true`) to be reached
  -- a single misconfigured/forgotten variable always falls back to
  testnet.
