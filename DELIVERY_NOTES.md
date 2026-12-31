# DELIVERY NOTES — crypto_quant_framework

> **Update (P0 audit baseline, commit `c282d33`)**: the statement below that
> "pytest was never actually executed in this sandbox" is superseded by the
> P0 audit (`docs/ARCHITECTURE_AUDIT.md`). Measured on macOS 26.5.2 arm64
> with `uv run pytest tests/ -v`: **613 passed, 8 deselected (`live`)**,
> coverage **80%**; `uv run mypy .` reports **883 errors in 94 files**
> (strict mode, non-blocking in CI); `uv run ruff check .` reports **1051**
> findings (mostly `FURB157`). Raw logs are in `docs/p0/`. Real network
> order lifecycle, Docker image build, and byte-level Hyperliquid signing
> compatibility remain unverified — treat the "Known risks & unverified
> items" section below as still authoritative for live trading.

> **Update (realtime-latency observability pass)**: a new `observability/`
> package was added after this document was written, with latency
> checkpoint instrumentation wired into the mock market-data adapter, the
> Parquet store's write path, and the order executor's submission path, plus
> a diagnosis report at `observability/REALTIME_ANALYSIS.md`. That report
> answers (with measured numbers, clearly labeled real-vs-proxy) whether
> `storage/parquet_store.py` blocks the market-data event loop, whether the
> dashboard risk gate hits SQLite on every approval, whether WAL mode is
> enabled, and how conservative each exchange adapter's WS heartbeat/backoff
> parameters are. Read it before starting any of the follow-on async-write,
> risk-in-memory, WAL, or WS-tuning tasks it was written to unblock.

**Read this entire document, especially "Known risks & unverified items"
and the "Go-live checklist", before connecting any adapter in this
repository to a real exchange account — testnet or mainnet.**

This note summarizes the state of the project as of the final integration
pass: what was built, what was verified and how, and — most importantly —
what was **not** verified and must not be assumed to work.

---

## 1. Final project structure

```
crypto_quant_framework/
├── Dockerfile                      Multi-stage build (builder -> runtime), all 3 adapters included
├── docker-compose.yml              App container + SQLite/Parquet volumes + optional .env
├── .env.example                    Every env var any adapter reads; no real values
├── pyproject.toml                  Single dependency set for core + all adapters (no conflicts)
├── alembic.ini
├── README.md                       Original architecture/contract doc (unchanged in substance)
├── DELIVERY_NOTES.md                <- this file
│
├── core/                           Unified, exchange-agnostic data models
│   timestamp.py  symbol.py  precision.py  contract.py
│   market_data.py  order.py  trade.py  position.py  balance.py
│
├── exchange_interface/             Abstract interfaces + shared infrastructure
│   errors.py                        Unified exception hierarchy
│   auth.py                          AuthStrategy abstraction
│   market_data_interface.py         MarketDataInterface (streaming)
│   trading_interface.py             TradingInterface (orders/positions/balances/rules)
│   registry.py                      NEW: exchange+market -> adapter-pair factory/registry
│   common/                          NEW: code shared across adapters, extracted this pass
│     backoff.py                       ReconnectBackoff (was duplicated 3x)
│     env.py                           env_bool() (was duplicated 2x)
│   mock_adapter/                    Reference implementation + fault injection
│     mock_state.py  mock_market_data.py  mock_trading.py
│
├── backtest/                      NEW (a later pass, after execution/ was added):
│   historical-candle replay + cost model (fees, slippage, perpetual funding) +
│   simulated fill/position/equity engine, reusing the exact same
│   strategy.interfaces.Strategy / risk.dashboard_risk_gate.DashboardRiskGate
│   contracts execution/ and the mock adapter already use. See backtest/README.md for
│   the full design, cost-model assumptions, and its own "what was/wasn't verified"
│   disclosure -- also never executed in this sandbox, for the same reason as below.
├── adapters/                       Real exchange adapters (see §2 for completion status)
│   binance/        Spot + USDT-M Linear Perpetual Futures
│   bybit/           Spot + USDT-margined Linear Perpetual (V5 API)
│   hyperliquid/     Spot + Perpetual (on-chain DEX)
│
├── storage/                        Persistence layer (SQLite + Parquet/DuckDB), unchanged
├── risk/  strategy/                Interface placeholders, unchanged (no real logic yet)
├── execution/                      NEW (a later pass, after this document was written):
│   real OrderExecutor implementation (idempotent submission, timeout-safe retry,
│   partial fills, cancel races, reconciliation + kill switch). See execution/README.md
│   for the full design and its own, separate "what was/wasn't verified" disclosure --
│   it was not executed in this sandbox either, for reasons stronger than this
│   document's own §3f (see that README). `web_dashboard/backend/rebalance_service.py`
│   was also updated in that pass to route through the new executor instead of calling
│   `place_order` directly; see execution/README.md "web_dashboard behavior change".
│
└── tests/
    ├── conftest.py, test_core_models.py, test_precision_properties.py, test_mock_adapter_contract.py
    ├── adapters/binance/   adapters/bybit/   adapters/hyperliquid/   (each adapter's own unit/contract tests)
    └── integration/                NEW
        └── test_adapter_conformance.py   Parametrized conformance suite, all 7 targets (see §3)
```

Nothing in `core/`, `storage/`, `risk/`, `strategy/`, `execution/`, or any
adapter's already-reviewed trading/market-data/auth/error-mapping logic
was rewritten in this pass — the changes made this pass are additive
(`registry.py`, `common/`, `tests/integration/`) plus a small number of
narrow, mechanical edits described in §4.

---

## 2. Adapter completion status

All three adapters implement **both Spot and Linear Perpetual** (or Spot +
Perpetual for Hyperliquid), with full order placement/cancel/query,
position/balance queries, trading-rule lookup, and streaming market data
(candles/trades/order book, funding for perpetual). Details and the exact
list of known gaps are in each adapter's own `README.md`
(`adapters/<exchange>/README.md`) — read those before use; this section
is only a summary pointer, not a replacement for them.

| Capability | Binance | Bybit | Hyperliquid |
|---|---|---|---|
| Spot: orders/cancel/query/balances/rules | ✅ | ✅ | ✅ |
| Perpetual: orders/cancel/query/positions/balances/rules | ✅ | ✅ | ✅ |
| Leverage / margin mode | ✅ (futures) | ✅ (linear) | ✅ (combined `updateLeverage` call) |
| Funding rate stream | ✅ (perp only) | ✅ (perp only, prediction not settlement) | ✅ (perp only) |
| WS reconnect + backoff | ✅ | ✅ | ✅ |
| Hedge / dual-side position mode | N/A (Binance supports one-way by default here) | ❌ **one-way only, see §3d below** | N/A (Hyperliquid has no hedge mode) |

None of the three has ever completed a real order lifecycle against a live
exchange. See §3 for exactly why and what that means.

---

## 3. ⚠️ Known risks & unverified items — READ ALL OF THIS

### a) No adapter has been tested against a real network

* **Binance**: the only network-touching test file
  (`tests/adapters/binance/test_testnet_connectivity.py`) targets
  `testnet.binance.vision` / `testnet.binancefuture.com`. In this
  development sandbox, DNS resolution for those hosts failed outright —
  the sandbox has no general outbound internet access. The test is
  written to **skip** (not silently pass) when that happens, and it did
  skip, recording the DNS failure as the skip reason.
* **Hyperliquid**: same situation —
  `tests/adapters/hyperliquid/test_network_connectivity.py` targets
  `api.hyperliquid-testnet.xyz` and also hit DNS resolution failure in
  this sandbox, and also self-skips rather than faking a pass.
* **Bybit**: different failure mode — `tests/adapters/bybit/test_testnet_connectivity.py`
  targets `api-testnet.bybit.com`. Here the TCP/TLS connection actually
  *succeeded*, but Bybit's edge returned **HTTP 403 Forbidden** before any
  normal `retCode` JSON body — consistent with a cloud/datacenter-IP-based
  block on Bybit's side (this sandbox's outbound IP), not a bug in the
  adapter's request construction. This is a *more* informative failure
  than a DNS error (it got to a server), but it is **not** a successful
  connectivity proof either.

**Net effect: zero bytes of real exchange traffic have ever been sent or
received by any of the three adapters.** Everything claimed to work below
was verified by (i) unit tests against hand-written fixtures, (ii)
contract tests against in-memory fakes, and/or (iii) manual code review —
never by talking to Binance, Bybit, or Hyperliquid's actual servers. This
is the single most important fact in this document.

### b) Hyperliquid's signing implementation is hand-rolled and NOT production-grade

`adapters/hyperliquid/crypto_minimal.py` implements Keccak-256, secp256k1
point arithmetic, and RFC 6979 deterministic ECDSA using only the Python
standard library, because the development sandbox had no network access
and none of `eth_account`/`eth_abi`/`web3`/`coincurve`/`ecdsa` installed —
there was no audited signing library available to use.

What **was** verified (self-consistency only):
* Keccak-256 matches the published test vector for `keccak256("abc")`.
* The secp256k1 group-order check (`N · G == point at infinity`) passes.
* ECDSA sign/verify round-trips correctly and is deterministic (RFC 6979).

What has **NOT** been verified:
* No security audit of the hand-rolled big-integer arithmetic (not
  constant-time — plausible timing side-channel exposure).
* **No verified byte-level wire-compatibility with Hyperliquid's real
  signing scheme.** Hyperliquid's actual action-hashing uses `msgpack`;
  this code substitutes a canonical sorted-JSON encoding instead because
  `msgpack` was unavailable in the sandbox. This is explicitly flagged in
  `auth.py`'s docstring as the single most likely reason a real signed
  request from this code would be rejected.

**Before connecting to any Hyperliquid account — testnet included — you
must:**
1. Replace `crypto_minimal.py`'s usage inside `auth.py` with an audited
   library (`eth_account.Account.sign_typed_data` or equivalent).
2. Cross-verify signature bytes against the official
   `hyperliquid-python-sdk` (or another trusted implementation) signing
   the *exact same payload*, byte-for-byte, before trusting any signature
   this code produces.

### c) All three order-status-machine mappings are documentation-derived, never lifecycle-verified

Binance's status mapping (`adapters/binance/order_mapping.py`), Bybit's
`_STATUS_MAP` (`adapters/bybit/trading.py`), and the state transitions
exercised in Hyperliquid's order handling were all written by reading each
exchange's API documentation. **None of them has ever been checked
against a real order's actual NEW → PARTIALLY_FILLED → FILLED / CANCELED
/ REJECTED / EXPIRED lifecycle on a live account.** Each adapter's own
README flags this as its single highest-risk area for human review — it
is restated here because it is the item most likely to cause a silent,
expensive mistake (believing a filled order is still open, or vice versa)
if skipped before going live.

### d) Bybit is one-way position mode only

`BybitLinearTrading` always submits `positionIdx=0`. It does not support
Bybit's hedge mode (separate long/short legs via `positionIdx` 1/2). If
the target Bybit account is ever switched to hedge mode, **every order
placed through this adapter will be rejected** with a Bybit parameter
error. `BybitRestClient.switch_position_mode` exists but is never called
automatically — confirm the account's position mode before relying on
this adapter.

### e) Margin/liquidation risk constants are placeholders across all three exchanges

* Binance: `maintenance_margin_rate`/`liquidation_fee_rate` in
  `ContractSpec.perpetual` are fixed constants (`0.004`/`0.0075`), not
  read from Binance's real tiered `leverageBracket` endpoint.
* Bybit: the same two fields are placeholders; Bybit's real, tiered values
  live on `/v5/market/risk-limit`, which this adapter does not call.
* Hyperliquid: `maintenance_margin_rate` is derived as
  `1 / (2 × max_leverage)` — a simplification of Hyperliquid's documented
  risk model, not the exact published formula; `liquidation_fee_rate` is
  hardcoded to `0`.

**None of these three sets of numbers may be used for real
liquidation-distance / risk-of-ruin calculations.** They exist only so
`ContractSpec` has a complete, type-valid shape.

### f) pytest has never actually been executed in this development sandbox

This is a cross-cutting caveat that applies to **every** "tests pass" or
"verified" statement anywhere in this repository (including the
conformance suite added this pass, §4 below): the tool environment used
to build and extend this project does not have a working
`pytest`/`aiohttp`/`websockets`/`httpx` runtime importable the way a real
`pip install -e ".[dev]"` environment would. Every claim of correctness in
this codebase — including this document's own description of the
integration conformance suite — rests on:

* manual line-by-line code review,
* `ast.parse()`-level syntax verification of every file touched,
* and, where noted, small standalone snippets run outside the pytest
  framework to sanity-check specific pieces of logic (e.g. the Keccak-256
  test vector).

**None of that is a substitute for actually running
`pytest tests/ -v`.** Doing so — in your own machine, a CI runner, or the
Docker image built from this repo — is a mandatory step before trusting
any part of this codebase, not an optional nicety. Treat every "✅" and
every "contract test covers this" statement in this document and in the
adapters' own READMEs as *"believed correct by review, not proven by
execution"* until you have run the suite yourself and seen it pass.

---

## 4. What this integration pass actually did

1. **`tests/integration/test_adapter_conformance.py`** — a parametrized
   suite that runs the *same* `TradingInterface`/`MarketDataInterface`
   contract assertions (valid order placement, idempotent
   `client_order_id` resubmission, `InvalidSymbolError` for unknown/
   wrong-market symbols, `OrderNotFoundError` on cancel, `ContractSpec`
   shape) against 7 targets: `mock`, `binance-spot`, `binance-perpetual`,
   `bybit-spot`, `bybit-perpetual`, `hyperliquid-spot`,
   `hyperliquid-perpetual`. Every real-adapter target is wired to a small,
   hand-rolled in-memory fake of that exchange's own REST transport
   (mirroring the `Fake*Rest` doubles each adapter's own test suite
   already uses) — **no network access, anywhere, in this file.** This
   proves Python-level interface conformance (signatures, exception
   types, return shapes) across all three real exchanges plus the mock
   reference implementation; it does **not** and cannot prove wire-level
   correctness against the real exchanges (see §3a).

2. **Duplication check across the three adapters** found:
   * The exact same hand-rolled exponential-backoff reconnect policy
     (`1.0s/2.0s initial, doubling, capped at 30s`) independently written
     in `adapters/binance/ws_client.py`, `adapters/bybit/ws_client.py`,
     and `adapters/hyperliquid/ws_client.py`.
   * The exact same `_env_bool(name, default)` environment-variable
     parsing helper independently written in `adapters/binance/config.py`
     and `adapters/bybit/config.py`.
   * **No** version conflicts or naming collisions between the three
     adapters were found — each lives in its own `adapters/<exchange>/`
     namespace, and none of them added a third-party dependency beyond
     what was already declared (`aiohttp`, `httpx`, `websockets`) — this
     was checked by scanning every `import`/`from` line under
     `adapters/`.

   Both duplicated pieces were extracted to
   `exchange_interface/common/backoff.py` (`ReconnectBackoff`) and
   `exchange_interface/common/env.py` (`env_bool`). Each adapter's
   `ws_client.py`/`config.py` now imports and delegates to the shared
   implementation **with the exact same initial/max values each adapter
   already had**, preserving behavior — no adapter's actual
   trading/market-data/auth/error-mapping logic was touched. (One
   pre-existing copy/paste indentation slip was found and fixed in
   `adapters/binance/ws_client.py`'s reconnect loop while making this
   change — see that file's git history / this note for the fix; it had
   no observable effect before this pass only because it was never
   exercised by any executed test, which is itself a direct illustration
   of risk item §3f.)

3. **`exchange_interface/registry.py`** — a factory/registry so
   strategy/execution code can request `create_adapter_pair("bybit",
   "perpetual")` (or `"hyperliquid"`/`"perpetual"`, `"binance"`/`"spot"`,
   `"mock"`/anything, etc.) and get back correctly-wired
   `MarketDataInterface`/`TradingInterface` instances without knowing
   which concrete classes or constructor arguments each exchange needs.
   Defaults to each adapter's own `*Config.from_env()` (so it inherits
   every adapter's existing testnet-by-default / double-confirmation-for-
   mainnet safety gates unchanged); accepts `config=`/`auth=`/`rest=`
   overrides for testing, exactly as the conformance suite uses it.

4. **`pyproject.toml`** — dependency list re-verified (not changed in
   substance): every import across all three adapters was scanned and
   confirmed to resolve to either the Python standard library or a
   package already declared (`aiohttp`, `httpx`, `websockets`, plus the
   storage/test dependencies already present). No version conflicts to
   resolve because no adapter introduced a new or conflicting pin.

5. **Dockerfile** — converted to an explicit two-stage build
   (`builder` installs into a venv with build tooling; `runtime` copies
   only the venv + source, no compilers) and now copies `adapters/` (it
   was previously omitted, meaning the image built from the prior
   Dockerfile did not contain any of the three exchange adapters at all).

6. **docker-compose.yml** — adds an `./adapters:/app/adapters` dev-mount
   (previously missing, same gap as the Dockerfile) and an optional
   `.env` file load (`required: false`, so it still runs with no `.env`
   present) instead of the previous hardcoded "no credentials" comment.

7. **`.env.example`** — lists every environment variable any adapter
   reads (`BINANCE_API_KEY`/`BINANCE_API_SECRET`/`BINANCE_TESTNET`/
   `BINANCE_USE_MAINNET`/`BINANCE_RECV_WINDOW_MS`, the Bybit equivalents,
   `HYPERLIQUID_PRIVATE_KEY`/`HYPERLIQUID_TESTNET`/
   `HYPERLIQUID_MAINNET_CONFIRM`), with no real values and a comment on
   each exchange's testnet/mainnet double-confirmation switch.

---

## 5. Docker build verification — read before assuming this was tested

**The Docker image was never actually built in this session.** The tool
environment available for this task has no `docker` binary, daemon, or
equivalent container-build capability reachable from any available tool
— there is no shell/subprocess/command-execution tool in this session at
all, so `docker build` (or any other CLI command) could not be invoked,
checked for availability, or attempted. This is stated plainly rather
than guessed at: no probe "found docker unavailable" — there was simply no
mechanism to check or run it.

What **was** done instead, as the closest verifiable substitute:
* The Dockerfile's `COPY` lines were checked against the actual directory
  listing of this repository (including the newly-added `adapters/` and
  `exchange_interface/common/`) to confirm every path referenced exists.
* Every Python file touched or added in this pass was parsed with
  `ast.parse()` to confirm it is syntactically valid (a necessary but far
  from sufficient condition for `pip install .` / `pytest` to succeed
  inside the image).
* `docker-compose.yml` was parsed with a YAML parser to confirm it is
  structurally valid.

**None of that is equivalent to a real `docker build .` /
`docker compose up --build`.** Before relying on this image, run both of
those yourself in an environment with Docker installed, and treat any
failure as a real finding, not a sandbox artifact.

---

## 6. Go-live checklist

Work through this list, in order, before connecting any adapter to a
testnet account you care about — and do **not** proceed to mainnet for
any exchange until its testnet items are all checked and you have run
real trades through it.

### Before any testnet connection
- [ ] Run `pytest tests/ -v` and `mypy .` yourself (laptop or CI) —
      neither has ever actually executed in this development sandbox
      (§3f). Fix anything that fails; do not assume the "contract tests"
      described in this document are passing until you've seen it.
- [ ] Run `docker build .` and `docker compose up --build` yourself —
      neither has ever actually executed in this development sandbox
      (§5).
- [ ] Review each adapter's own `README.md` "Known limitations" section
      in full — this document only summarizes the highest-severity items.

### Binance
- [ ] Get separate Spot and Futures testnet API keys (they are
      independent accounts/keys) and confirm `test_testnet_connectivity.py`
      actually passes (not skips) from your network.
- [ ] Manually place a handful of orders on testnet and compare the
      resulting `OrderStatus` transitions against `order_mapping.py`'s
      mapping table, specifically around `PENDING_CANCEL`/
      `EXPIRED_IN_MATCH` (§3c; these two native states have no 1:1 mapped
      slot in `core.order.OrderStatus`).
- [ ] If you need real liquidation-distance numbers, fetch
      `GET /fapi/v1/leverageBracket` yourself — do not use
      `ContractSpec.perpetual.maintenance_margin_rate`/`liquidation_fee_rate`
      from this adapter (§3e).

### Bybit
- [ ] Confirm `test_testnet_connectivity.py` passes from your network —
      the HTTP 403 seen in this sandbox strongly suggests an IP-based
      block specific to that sandbox, not a code defect, but this must be
      re-confirmed from wherever you actually deploy.
- [ ] **Confirm your Bybit account's position mode is one-way, not
      hedge**, before placing any linear order (§3d) — check via the
      Bybit UI or `GET /v5/position/list`.
- [ ] Manually place a handful of orders and compare the resulting
      `orderStatus` strings against `_STATUS_MAP` in `trading.py` (§3c).
- [ ] If you need real risk-limit numbers, call
      `/v5/market/risk-limit` yourself (§3e).

### Hyperliquid
- [ ] **Do not skip this one**: before any testnet connection, replace
      `crypto_minimal.py`'s usage in `auth.py` with `eth_account` (or
      another audited library), and cross-verify signature bytes against
      the official `hyperliquid-python-sdk` signing the identical payload
      (§3b). Treat every signature this code produces as unverified until
      that comparison has been done.
- [ ] Use a dedicated, small-balance API wallet — never a wallet holding
      funds you care about — even for testnet (per
      `adapters/hyperliquid/README.md` security warning (a)).
- [ ] Confirm `test_network_connectivity.py` passes from your network
      (DNS failed in this sandbox, so this was never actually reached).
- [ ] Manually place a handful of orders and observe the real
      `resting`/`filled`/`error` per-order statuses against this
      adapter's handling (§3c) — remember Hyperliquid is an on-chain
      order book with different finality semantics than a centralized
      matching engine (see the adapter's README §(c) on timeouts and
      partial-batch failure).

### Before mainnet, for any exchange
- [ ] All of that exchange's testnet checklist items above are done and
      passed, not just reviewed.
- [ ] You have personally run a real order through to FILLED and a real
      cancel through to CANCELED on testnet and watched the status
      transitions match expectations.
- [ ] You understand and accept that `maintenance_margin_rate`/
      `liquidation_fee_rate`/`max_leverage` values from this codebase are
      placeholders (§3e) and have wired in the real per-exchange values
      before using them for any risk decision.
- [ ] For Hyperliquid specifically: `crypto_minimal.py` has been fully
      replaced and the replacement's output has been cross-verified
      against another trusted implementation (§3b) — this is a hard
      blocker, not a nice-to-have.
