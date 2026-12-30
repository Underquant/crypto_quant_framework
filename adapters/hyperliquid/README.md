# Hyperliquid adapter

Spot + perpetual adapter for Hyperliquid (`api.hyperliquid-testnet.xyz` by
default), implementing this repository's `exchange_interface` contracts
(`AuthStrategy`, `MarketDataInterface`, `TradingInterface`) per the root
`README.md`.

```
adapters/hyperliquid/
  config.py          Testnet/mainnet URL + env var resolution, safety gate
  crypto_minimal.py  Illustrative, NON-AUDITED EVM signing primitives (see below)
  auth.py            HyperliquidWalletAuth(AuthStrategy) — EIP-712 wallet signing
  errors.py          Hyperliquid error-string -> exchange_interface.errors.* mapping
  symbols.py         Symbol <-> Hyperliquid native coin/pair + asset-index mapping
  http_client.py     Shared async REST transport for /info and /exchange
  ws_client.py       Reconnecting websocket client with heartbeat
  market_data.py     HyperliquidSpotMarketData / HyperliquidPerpMarketData
  trading.py         HyperliquidSpotTrading / HyperliquidPerpTrading
```

---

## ⚠️ SECURITY WARNINGS — READ ALL THREE BEFORE CONNECTING A REAL WALLET

### (a) Private key handling

* `HYPERLIQUID_PRIVATE_KEY` is read directly from the environment by
  `HyperliquidWalletAuth` / `config.py`. **Never** hardcode a private key in
  source, a config file, a log line, or a committed `.env` file.
* **Use a dedicated, small-balance "API wallet" / sub-account for this
  adapter — never your main wallet's private key.** Hyperliquid supports
  "API wallets" (sometimes called agent wallets) that can be authorized to
  trade on behalf of a main account with a spending/approval scope, which
  is exactly the blast-radius reduction you want when handing a key to
  automated code. If this adapter, this framework, or any dependency has a
  bug, the maximum loss should be "what's in the small trading sub-wallet,"
  not "my entire portfolio."
* This code never logs the private key and derives only the wallet address
  (via `identity()`) for logging/metrics — but it also does **not**
  implement any secret-management integration (no KMS/HSM/keychain). If you
  productionize this, load the key from a secrets manager, not a plain
  environment variable, and keep it out of process-dump/core-dump paths.
* `config.py` defaults to testnet and requires **two** separate
  confirmations (`HYPERLIQUID_TESTNET=false` AND
  `HYPERLIQUID_MAINNET_CONFIRM=I_UNDERSTAND_THIS_USES_REAL_FUNDS`) before it
  will even construct a mainnet configuration. Do not remove this gate.

### (b) The signing implementation is NOT production-grade — replace it before mainnet

`crypto_minimal.py` hand-rolls Keccak-256, secp256k1 point arithmetic, and
RFC 6979 deterministic ECDSA using **only the Python standard library**
(`hashlib`, `hmac`, big integers). This was necessary because the sandbox
this adapter was developed in had **no network access and none of
`eth_account`, `eth_abi`, `web3`, `coincurve`, or `ecdsa` installed** — so
there was no audited signing library available to call.

What has been verified about it (see
`tests/adapters/hyperliquid/test_crypto_minimal.py`):
* Keccak-256 matches the published test vector for `keccak256("abc")`.
* The secp256k1 group-order check (`N * G == point at infinity`) passes,
  which exercises point addition, doubling, and modular inverse together.
* ECDSA sign/verify round-trips correctly and is deterministic (RFC 6979):
  identical inputs always produce a byte-identical signature.

What has **NOT** been verified, and why you must not trust it with real
funds:
* **No security audit.** Nobody with cryptography-implementation expertise
  has reviewed this code. Big-integer Python arithmetic is not
  constant-time, so this implementation is very likely vulnerable to
  timing side-channel attacks against the private key, among other risks
  a from-scratch crypto implementation can carry.
* **No verified wire-compatibility with Hyperliquid's real signing scheme.**
  The exact byte-level encoding Hyperliquid's backend expects for its
  "phantom agent" EIP-712 struct (particularly the msgpack-based action
  hashing it uses — this code substitutes a sorted-JSON encoding because
  `msgpack` is not available in this sandbox, see `auth.py`'s
  `_action_connection_id` docstring) has not been confirmed against a live
  request. **Treat every signature this code produces as unverified until
  you have tested it end-to-end against the real testnet from an
  environment with network access**, ideally by cross-checking against the
  official `hyperliquid-python-sdk` + `eth_account` signing the exact same
  payload and comparing signatures byte-for-byte.

**Before connecting to mainnet, or any testnet account you care about,
replace `crypto_minimal.py`'s usage inside `auth.py` with `eth_account`**
(`Account.sign_typed_data` / `Account._sign_hash` equivalents) or another
audited EVM signing library. The integration point is intentionally
narrow: `HyperliquidWalletAuth.sign()` is the only caller of
`crypto_minimal`'s signing functions, so swapping the implementation is a
contained change that does not need to touch `trading.py`, `market_data.py`,
or anything above the `AuthStrategy` boundary.

### (c) On-chain DEX vs. centralized exchange: finality and failure modes

Hyperliquid runs its own L1 ("HyperCore") with on-chain order matching,
liquidations, and funding — this is a materially different failure model
than Binance/Bybit's centralized matching engines, and this adapter's
retry/idempotency logic should be read with that in mind:

* **Hyperliquid advertises "no gas fees" for trading actions**, and that
  claim could not be independently re-verified against the live network
  from this sandbox (no network access). Treat it as the vendor's claim,
  not an independently confirmed fact, until you have checked current
  documentation/behavior yourself immediately before relying on it. Even if
  trading itself is gas-free, note that an L1 still has block-production
  timing: an action is not necessarily final the instant the REST call
  returns 200 — it still needs to be included and confirmed in HyperCore's
  block production. Do not assume "the HTTP response came back" ==
  "irreversibly settled."
* **Partial-batch failure is possible and must be handled by the caller.**
  Hyperliquid's order-placement response can report a per-order status
  inside a batch (`resting` / `filled` / `error`) — `trading.py`'s
  `_parse_order_response` only inspects the first entry of a single-order
  request; if you extend this adapter to submit multi-order batches, you
  must handle each entry's status independently, because on a centralized
  exchange "one API call = one atomic outcome" is often assumed, and that
  assumption does not hold here.
* **A "successful" response does not guarantee the order is working or
  will ever execute.** As on any exchange, `NEW`/`resting` can still end in
  `CANCELED` (self-trade prevention, post-only rejection, margin check at
  match time, etc.) — but on an on-chain book, you should additionally
  expect occasional **cancellations correlated with validator/sequencer
  issues** rather than purely "my own order parameters were bad." Treat any
  extended **silence** from both the REST ack and the websocket order-update
  channel as "unknown state, go query `get_order`" — never as implicit
  success.
* **Timeouts are genuinely ambiguous.** Exactly as the root README's
  `ExchangeTimeoutError` doc says: "sent but unknown outcome." On an L1,
  a slow block or a dropped connection on your side can both look like a
  timeout while the action is still perfectly capable of landing on-chain
  moments later. Always re-query order/position state after a timeout
  before retrying/resubmitting — resubmitting blindly risks a duplicate
  order if the first one did land (this adapter's `client_order_id`-based
  local idempotency map only protects you against retries you initiate
  with the *same process* that saw the original order; it does not protect
  you across a process restart).

---

## Testnet wallet setup

1. Generate (or designate) an EVM-compatible wallet dedicated to this
   adapter — e.g. with `eth_account.Account.create()` in a throwaway
   script, or any wallet tool. **Do not reuse a wallet that holds mainnet
   funds you care about, even for testnet experimentation.**
2. Fund it with Hyperliquid testnet USDC via Hyperliquid's testnet faucet
   (see Hyperliquid's docs/Discord for the current faucet process — this
   changes over time and could not be verified from this sandbox).
3. Export the private key and set it as an environment variable, never as
   a literal in code:
   ```bash
   export HYPERLIQUID_PRIVATE_KEY=<your testnet-only private key, no 0x needed>
   export HYPERLIQUID_TESTNET=true   # this is the default; set explicitly if you like
   ```
4. Construct the adapters:
   ```python
   from adapters.hyperliquid.config import HyperliquidConfig
   from adapters.hyperliquid.auth import HyperliquidWalletAuth
   from adapters.hyperliquid.http_client import HyperliquidRestClient
   from adapters.hyperliquid.market_data import HyperliquidPerpMarketData
   from adapters.hyperliquid.trading import HyperliquidPerpTrading

   cfg = HyperliquidConfig.from_env()
   auth = HyperliquidWalletAuth(cfg.private_key_hex, signature_chain_id=cfg.signature_chain_id)
   rest = HyperliquidRestClient(cfg.rest_url, auth)

   market_data = HyperliquidPerpMarketData(rest, cfg.ws_url)
   await market_data.fetch_perp_universe()  # populates the Symbol <-> asset-index registry

   trading = HyperliquidPerpTrading(rest, auth, market_data.registry)
   ```
   (The spot equivalents are `HyperliquidSpotMarketData` /
   `HyperliquidSpotTrading`, sharing the same `SymbolRegistry` pattern via
   `fetch_spot_universe()`.)

Switching to mainnet requires **both** `HYPERLIQUID_TESTNET=false` and
`HYPERLIQUID_MAINNET_CONFIRM=I_UNDERSTAND_THIS_USES_REAL_FUNDS` — see
warning (a) above. Do this only after replacing `crypto_minimal.py` per
warning (b).

---

## Capabilities implemented

| Area | Spot | Perpetual |
|---|---|---|
| Market data: candles, trades, order book | ✅ | ✅ |
| Funding rate stream | N/A (raises `InvalidSymbolError`, matching the interface contract) | ✅ (`activeAssetCtx` channel) |
| Place order (market/limit) | ✅ | ✅ |
| Cancel order | ✅ | ✅ |
| Query order / open orders | ✅ | ✅ |
| Get balances | ✅ (spot wallet) | ✅ (margin account, via `clearinghouseState`) |
| Get positions | ✅ (always `[]`, spot has none) | ✅ |
| Get trading rules (`ContractSpec`) | ✅ | ✅ |
| Set leverage / margin mode | N/A (default no-op, per interface contract) | ✅ (mapped onto Hyperliquid's combined `updateLeverage` call — see below) |
| WebSocket reconnect + heartbeat | ✅ | ✅ |

### Market orders

Hyperliquid's order action always carries a limit price — there is no
separate "true market order" type. A `MARKET` order from this adapter's
`place_order()` is translated into an aggressively-priced IOC limit order
(reference mid price ± 5% slippage, fetched via `POST /info {"type":
"allMids"}`), which mirrors how Hyperliquid's own SDKs implement "market
order" semantics. If you need a different slippage tolerance, that constant
(`_DEFAULT_MARKET_SLIPPAGE` in `trading.py`) is the place to change it.

### Margin mode / leverage mapping

Hyperliquid has **no standalone "set margin mode" action** — `updateLeverage`
takes both the leverage value and an `isCross` boolean together in one
call. This adapter maps the unified interface's two separate methods onto
that one call:

* `set_leverage(symbol, leverage)` resubmits with the last-known margin
  mode (defaulting to cross if never set).
* `set_margin_mode(symbol, margin_mode)` resubmits with the last-known
  leverage (defaulting to 1x if never set).

Both calls remember what they last sent (`_leverage_state`) so the other
one doesn't silently reset it. This is a faithful mapping of the unified
interface's *intent* onto Hyperliquid's actual API shape, but note it is
**not** a single atomic "flip margin mode only" primitive the way some
other exchanges expose it — every `set_margin_mode` call re-sends a
leverage value too.

---

## Known limitations (read before relying on exact numeric output)

1. **Error mapping is substring-based, not code-based** (see `errors.py`'s
   module docstring for the full discussion). Hyperliquid has no stable
   numeric error-code registry; this adapter classifies error text by
   keyword matching, which can mis-classify a worded-differently error into
   the generic `ExchangeError` catch-all, or in principle false-positive
   match. Treat `raw_message`/`raw_code` as the source of truth for
   anything you need to branch on precisely.
2. **The EIP-712 action-hashing scheme in `auth.py` is best-effort, not
   verified.** See warning (b) above — it has not been tested against a
   live Hyperliquid response. In particular, Hyperliquid's real action
   hashing uses `msgpack`, which is unavailable in this sandbox; this
   adapter substitutes a canonical sorted-JSON encoding instead. **This is
   the single most likely reason a real signed request from this exact
   code would be rejected by Hyperliquid today.**
3. **Websocket payload field names in `market_data.py`'s `normalize_*`
   methods follow Hyperliquid's publicly documented shapes but were not
   cross-checked against a live feed** (no network access during
   development — see `tests/adapters/hyperliquid/test_network_connectivity.py`,
   which honestly reports the sandbox's lack of egress rather than faking a
   pass).
4. **Perpetual maintenance-margin-rate / liquidation-fee-rate values
   in `market_data.py`'s `fetch_funding_contract_spec` are a simplified
   approximation** (half of the max-leverage-implied initial margin, zero
   liquidation fee) — Hyperliquid's actual risk model is more nuanced
   (tiered margin requirements) and this should not be used for real
   liquidation-distance calculations without replacing it with the exact
   published formula.
5. **No msgpack-accurate batch-order support.** `place_order`/`cancel_order`
   submit one order per call; batching multiple orders in one `/exchange`
   call (which Hyperliquid supports) is not implemented.
6. **This adapter's own test suite could not be executed end-to-end in the
   sandbox it was authored in** — see
   `tests/adapters/hyperliquid/` and the top-level task summary for exactly
   what was and wasn't verified by running code versus by static review.

---

## Testing

```bash
pytest tests/adapters/hyperliquid -v
```

Test modules:

* `test_crypto_minimal.py` — Keccak-256 known test vector, secp256k1 group
  structure, ECDSA determinism/round-trip (all flagged as validating
  *self-consistency*, not production-readiness — see warning (b)).
* `test_auth.py` — `HyperliquidWalletAuth` satisfies the `AuthStrategy`
  contract, never leaks the private key, signs via `body_extra` (not
  headers), per the root README's §3.3.
* `test_errors.py` — error-string classification table.
* `test_symbols.py` — `Symbol` <-> native asset-index round trips.
* `test_market_data_normalize.py` — `normalize_candle/tick/orderbook/funding`
  against representative fixture payloads, and the funding-subscription
  spot/perp contract (`InvalidSymbolError` for spot).
* `test_serialization.py` — outgoing `/exchange` request-body shape
  (asset index, string-typed price/size, reduce-only, cloid derivation).
* `test_contract_spot.py` / `test_contract_perp.py` — contract tests
  mirroring `tests/test_mock_adapter_contract.py`'s structure, run against
  an in-memory fake REST transport (`FakeHyperliquidRest` in `conftest.py`)
  so they need no network.
* `test_network_connectivity.py` — a real, unmocked HTTPS call to
  `api.hyperliquid-testnet.xyz/info`. Skips (with the real failure reason
  recorded) if the environment has no egress, rather than faking a pass.
