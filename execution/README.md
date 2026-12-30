# execution/ — Order Executor

This package turns a strategy's output (an `OrderIntent` or a `TargetPosition`) into a
real submitted order through a `TradingInterface`, with the idempotent-submission,
partial-fill, timeout-safe-retry, cancel, and reconciliation behavior the original
project plan's "阶段5：执行器" called for and which `execution/interfaces.py` previously
left as `raise NotImplementedError` placeholders. This README is the delivery note for
that work: what was implemented, how its safety guarantees actually hold, what was and
was not verified, and what still needs human review before any of this is pointed at a
real exchange.

Read this together with the root `DELIVERY_NOTES.md` (same project, same honesty
conventions) and `exchange_interface/mock_adapter/`'s own docs — nothing in this
package has ever talked to a real exchange; see "Testing" below for exactly what was
and wasn't verified.

## Files

| File | Responsibility |
|---|---|
| `interfaces.py` | Abstract contract (`OrderExecutor`, `IdempotencyKeyGenerator`, `ExecutionResult`) — unchanged in shape, widened with optional kwargs only. |
| `idempotency.py` | `DeterministicIdempotencyKeyGenerator` — stable `client_order_id` from `(decision_id, intent fields)`. |
| `risk_gate.py` | `RiskApprover` protocol + `DashboardRiskGateApprover` (wraps `risk.dashboard_risk_gate.DashboardRiskGate`) + `AlwaysApprove` (test-only). |
| `order_executor.py` | `SqliteOrderExecutor` — the real `OrderExecutor` implementation: submission, retries, partial fills, cancel. |
| `reconciliation.py` | `Reconciler` — `reconcile_once()` + an optional `run_periodically()` loop. |
| `kill_switch.py` | Shared global halt flag, same SQLite key the dashboard's risk gate already reads/writes. |
| `storage.py` | Raw-`sqlite3` persistence for `orders`/`trades`/`account_snapshots`/`config`/`reconciliation_log`. |
| `target_position.py` | `target_position_to_intent()` — adapts `strategy.interfaces.TargetPosition` into an `OrderIntent`. |

## Order lifecycle: from strategy output to persistence

```
strategy.interfaces.TargetPosition / OrderIntent
            │
            │ (execution.target_position.target_position_to_intent, if starting
            │  from a TargetPosition rather than an OrderIntent)
            ▼
   OrderIntent + decision_id + reference_price
            │
            ▼
┌─────────────────────────────────────────────────────────────────┐
│ SqliteOrderExecutor.execute()                                   │
│                                                                   │
│ 1. client_order_id = idempotency.generate(intent, decision_id)  │
│ 2. Local storage lookup by client_order_id:                     │
│      - terminal row found      -> return it, nothing submitted  │
│      - non-terminal row found  -> query exchange, resume/poll,  │
│                                    do NOT call place_order       │
│      - no row                  -> continue to risk check        │
│ 3. risk_approver.approve(conn, draft_order, reference_price)    │
│      - rejected -> persist REJECTED order, return error         │
│ 4. place_order(), with a bounded retry loop:                    │
│      - NetworkError (incl. timeout)                              │
│            -> query get_order() before ever retrying:            │
│               found      -> resume as if submit succeeded        │
│               not found  -> safe to retry submission             │
│               ambiguous  -> STOP. Persist AMBIGUOUS order,       │
│                             log a reconciliation discrepancy,    │
│                             flip the shared kill switch.         │
│      - RateLimitError    -> sleep (Retry-After or backoff), retry│
│      - InvalidOrderParamsError / InvalidSymbolError /            │
│        InsufficientBalanceError / AuthenticationError            │
│                          -> non-retryable, persist REJECTED      │
│      - other ExchangeError -> backoff, retry                     │
│      - retries exhausted -> persist REJECTED ("retries exhausted")│
│ 5. On a successful place_order(): persist the order, then        │
│    record a synthetic Trade for whatever filled_quantity the     │
│    order already carries at this point (covers BOTH an instant   │
│    full fill -- e.g. the mock adapter's default behavior -- AND  │
│    an order handed back already PARTIALLY_FILLED), then poll     │
│    get_order() while still non-terminal (bounded attempts),      │
│    recording each further fill-quantity increase the same way.   │
└─────────────────────────────────────────────────────────────────┘
            │
            ▼
   ExecutionResult(intent, order, error)      orders / trades tables (SQLite)
```

`cancel_with_retry(order)` follows the same "query before assuming" discipline: a
`NetworkError` during cancel triggers a `get_order()` check (it may have filled or
already canceled during the blip) before retrying the cancel itself, and an
`OrderNotFoundError` on cancel (the exchange says the order is already terminal) is
treated as the expected "already filled, so the cancel is rejected" race the delegated
objective calls out explicitly — not a failure — and resolved by querying for the real
terminal state.

## Idempotency: the actual guarantee, precisely

1. **Within one `execute()` call** (including its internal retry loop): the
   `client_order_id` is generated exactly once, at the top of `execute()`, and every
   `place_order`/`get_order` call inside that one call uses that same id. The exchange's
   own `clientOrderId` deduplication (every adapter implements this; the mock adapter's
   own `place_order` returns the existing order unchanged on a repeat id — see
   `mock_trading.py`) is the final backstop even if this module's own logic has a bug.

2. **Across separate `execute()` calls for "the same decision"** (e.g. a caller retrying
   after its own process crashed and restarted): this is only idempotent if the caller
   passes the **same `decision_id`** both times. `DeterministicIdempotencyKeyGenerator`
   hashes `(decision_id, symbol, side, order_type, quantity, price, time_in_force,
   reduce_only)` into the `client_order_id` — same inputs, same id, every time, with no
   randomness. `execute()`'s first step is always a local-storage lookup by that id,
   and if found, it **never calls `place_order` again** — it queries the exchange for
   the real current state first (see the lifecycle diagram above).

3. **If `decision_id` is omitted**, `DeterministicIdempotencyKeyGenerator` falls back to
   a random id. This provides **no** cross-call idempotency at all — this is
   intentional (explicit, not a silent default pretending to be safe) and is meant only
   for one-shot/manual/test calls. Every real caller in this delivery
   (`web_dashboard/backend/rebalance_service.py`) always passes a `decision_id`.

4. **A decision that was once `REJECTED`** (by risk, or because retries were exhausted)
   is terminal in local storage and will be returned unchanged on a repeat call with the
   same `decision_id` — it is **not** automatically retried even if the underlying
   condition (e.g. the kill switch) has since cleared. A caller that wants to retry a
   rejected decision after fixing the underlying issue must mint a new `decision_id`
   (e.g. append a retry counter or timestamp). This is a deliberate conservative choice,
   not an oversight — see "Known limitations" below for the tradeoff.

## Reconciliation

`execution.reconciliation.Reconciler.reconcile_once()`:

1. Fetches `get_balances()`, `get_positions()`, `get_open_orders()` from the exchange.
2. Compares every **locally-open** order (`status IN ('NEW', 'PARTIALLY_FILLED')` in the
   `orders` table) against the exchange's live view — querying `get_order()` directly if
   an order isn't in the open-orders list (it may simply have gone terminal, not
   vanished).
3. Compares current balances/positions against the **last locally-recorded snapshot**
   (if any — a first-ever run has nothing to compare against and reports no
   balance/position discrepancies, by design).
4. Writes a fresh `account_snapshots` row (the new baseline for next time) and a
   `reconciliation_log` row (even when clean — "ran, found nothing" is itself a fact
   worth recording, not silence). **This is the only writer of `account_snapshots` in
   the whole project** — see "account_snapshots now has a writer" below for what that
   fixes and what it still requires from an operator. The write is wrapped in its own
   `try/except`, deliberately separate from the discrepancy-detection code above and
   the kill-switch/log-append code below: a failure persisting this one row (disk
   full, whatever) is logged and does **not** prevent this same pass's
   already-computed discrepancies from flipping the kill switch and being logged/
   alerted on — the snapshot write is not load-bearing for reconciliation's actual
   safety job, only for the *next* pass's comparison baseline and for the dashboard's
   `account_notional_cap` (see below).

### account_snapshots now has a writer

Previously `account_snapshots` had no writer anywhere in this project — every
dashboard feature built on top of it (`GET /api/dashboard/performance`,
`GET /api/dashboard/positions`, and the strategy-instance capital-allocation feature's
`account_notional_cap`, see `web_dashboard/README.md`) always saw an empty table and
either showed "no data yet" or, for allocation, rejected every preview/confirm outright.
Step 4 above closes that gap: **every `reconcile_once()` pass now persists one row**,
mapping `TradingInterface.get_balances()`'s `Balance(asset, free, locked, updated_at)`
directly onto `balances_json`'s `{"asset", "free", "locked"}` (the `.total` property is
not stored — every reader re-derives it as `free + locked`, same as
`Balance.total` itself does) and `get_positions()`'s positions onto `positions_json`
the same way `execution/storage.py`'s `upsert_account_snapshot` already did before
this fix (that function itself did not change — it was simply never called from
anywhere).

**Design choices made, stated explicitly:**

* **One row per pass, history retained** — `upsert_account_snapshot` is keyed
  `UNIQUE(exchange, snapshot_at_ms)`; since `snapshot_at_ms` is the wall-clock time of
  that pass, two passes essentially always land on different milliseconds and each
  becomes a new row. The `ON CONFLICT ... DO UPDATE` only matters for two writes that
  land in the exact same millisecond for the same exchange (a safety net, not the
  normal path). This matches `get_latest_account_snapshot`'s own
  `ORDER BY snapshot_at_ms DESC LIMIT 1` query and the identical query
  `web_dashboard/backend/db.py`'s `list_account_snapshots` uses — both "give me the
  latest snapshot" readers agree on what "latest" means, and `GET
  /api/dashboard/performance`'s equity-curve history depends on every pass's row
  surviving, not just the newest.
* **New precondition for the dashboard: reconcile at least once.** `account_snapshots`
  can still be empty for an exchange — a fresh deployment, or any exchange
  reconciliation has genuinely never run against. That is no longer "this feature is
  unimplemented", it is "no one has run `reconcile_once()` for this exchange yet" —
  `web_dashboard/backend/allocation_service.py`'s rejection reason says exactly that
  (and points at this file) rather than a generic refusal. **Run
  `Reconciler.reconcile_once()` at least once for an exchange before relying on that
  exchange's performance curve, positions view, or capital-allocation feature in the
  dashboard.**
* **A failed snapshot write never masks a real discrepancy** — see step 4's
  `try/except` note above; covered by
  `tests/test_execution_order_executor.py::TestReconciliation::test_snapshot_write_failure_does_not_mask_discrepancy_or_kill_switch`.
5. **Any** discrepancy flips the shared kill switch (`execution.kill_switch.set_halted`)
   — discrepancies are never only logged. This blocks the next
   `SqliteOrderExecutor.execute()` call (via `DashboardRiskGateApprover`, which reloads
   the same flag every call) and the dashboard's own `rebalance_service.confirm_rebalance`
   (via `risk_service.load_risk_gate`, same flag, same table). A human must clear the
   flag (edit the `dashboard_risk_limits` config row, or build an admin endpoint for it —
   none exists in this delivery, matching `web_dashboard/README.md`'s existing "已知限制"
   that there is no admin endpoint for this key yet) after reviewing what the log shows.

`reconcile_once()` is a plain coroutine — nothing in this package starts a timer.
`Reconciler.run_periodically(interval_seconds)` is an **optional** convenience loop
(catches and logs unexpected exceptions so one bad pass doesn't kill the loop) that a
caller can `asyncio.create_task(...)` if it wants one; wiring it into
`agent_management`'s scheduler, a cron job, or a supervisor process is equally valid and
is left to the deployment, not decided here.

### FIXED: immediate-terminal orders used to get zero `trades` rows

`SqliteOrderExecutor._poll_until_settled_or_return` used to initialize its fill-delta
baseline from `order.filled_quantity` itself, silently assuming that whatever fill
amount an order already carried the moment it reached this function (e.g. a market
order the mock adapter -- or any adapter that fills synchronously inside
`place_order` -- marks fully `FILLED` *before* this function ever sees it, which is
this project's own default test scenario) had already been recorded as a `trades`
row by someone else. Nothing ever did. The practical effect: any order that arrived
here already terminal, or already `PARTIALLY_FILLED` with a nonzero
`filled_quantity` set directly by `place_order`'s own response, got **zero** `trades`
rows for that amount -- only `orders.filled_quantity` was ever reliable. This was the
exact, confirmed reason `execution/position_aggregator.py` deliberately aggregates
from `orders` rather than `trades` (see that module's docstring) and was recorded as
known limitation #9 in `strategy/MULTI_STRATEGY_DESIGN.md` §5.

This is now fixed: the fill-delta baseline starts at `Decimal("0")` instead, so
whatever fill state an order already carries on entry -- terminal or not -- is
recorded through the same deterministic, idempotent `trade_id` scheme
(`f"{client_order_id}:fill:{cumulative_filled_quantity}"`) used for every other
observed delta. Re-observing the same order at the same cumulative
`filled_quantity` (e.g. the idempotent short-circuit path in `execute()`, or a
retried poll that made no further progress) recomputes the same `trade_id` and is a
safe `INSERT OR IGNORE` no-op, never a duplicate ledger entry. See
`tests/test_execution_order_executor.py::TestNormalExecution::test_instant_fill_records_a_trade_row`
and `::test_repeated_idempotent_check_does_not_duplicate_trade_row`.

A genuinely unrelated bug was found and fixed while verifying this: `storage.py`'s
`_SCHEMA` script used to create `ix_orders_strategy_instance_id` on the `orders`
table inside the very same `executescript()` call that creates that table -- before
the `strategy_instance_id` column itself exists (it is added afterward, by
`_ensure_strategy_instance_columns`, for backward compatibility with pre-multi-strategy
databases). This made `ensure_schema()` -- and therefore `connect()` -- raise
`sqlite3.OperationalError: no such column: strategy_instance_id` unconditionally on
any brand-new database, confirmed directly in a dependency-stripped sandbox
reproduction. The redundant, broken index statement was removed from `_SCHEMA`;
`_ensure_strategy_instance_columns` already (safely) creates the same index itself
once the column is confirmed present.

`execution/position_aggregator.py` was **deliberately NOT** switched to read from
`trades` instead of `orders` after this fix -- see that module's own "UPDATE"
docstring section for the full reasoning. In short: `orders` remains the strictly
more complete, unconditionally-populated source (every write path, including test
helpers that bypass the executor entirely, upserts `orders`; not all of them write
`trades`), and switching a safety-critical aggregation's data source for a benefit
that no longer exists (the fix above already closes the original gap for every order
that goes through the real executor) would only add regression risk.

### Known limitation: no independent trade-history cross-check

`exchange_interface.trading_interface.TradingInterface` exposes no "list recent fills"
method — only `get_open_orders`, `get_positions`, `get_balances`, `get_order`. There is
therefore no independent, exchange-reported fills feed to check local trade records
against. `Reconciler` compares each locally-open order's `filled_quantity` against what
`get_order()` reports right now, which catches "we think it's open but the exchange
says it's filled" and similar, but it is **not** equivalent to an independent
fills-ledger reconciliation. Closing this gap would need a new `TradingInterface`
method, implemented and verified against a real exchange's trade-history endpoint —
out of scope here, and this sandbox has no network access to verify such a thing
against a real exchange regardless (see root `DELIVERY_NOTES.md` §3a).

## web_dashboard behavior change

`web_dashboard/backend/rebalance_service.py`'s `confirm_rebalance()` previously built a
`core.symbol.Symbol` by hand per planned order and called
`pair.trading.place_order(...)` **directly**, once per order, with:

* a hand-rolled `client_order_id` (`f"dash-{request_id}-{symbol...}"`) that was never
  checked against local storage before submitting — a retried `confirm_rebalance` call
  (e.g. from a client-side retry on a dropped HTTP response) would regenerate the exact
  same id and rely entirely on the mock adapter's own dedup, with no local record and no
  resilience to a network error on the `place_order` call itself (a timeout there would
  have propagated as an `ExchangeError` with no attempt to find out whether the order
  actually went through);
* no SQLite persistence of the resulting order beyond the audit log's JSON blob
  (`web_dashboard/backend/db.py`'s `orders` table had a schema for this, but nothing
  wrote rows into it from the rebalance path);
* no interaction with any execution-layer risk check beyond the dashboard's own
  pre-submission `evaluate_rebalance` call.

It now builds an `OrderIntent` per planned order and calls
`execution.order_executor.SqliteOrderExecutor.execute()` with a `decision_id` derived
from `(request_id, symbol_canonical)`. **Behavior changes as a result:**

* Every submitted (or rejected, or left ambiguous) order is now a real row in the
  `orders` table — `services.get_orders()` / the dashboard's orders view will show them.
* A retried `confirm_rebalance` call for the same `request_id` (if the dashboard's own
  token-replay protection ever somehow let one through twice — it shouldn't, see that
  module's own invariants) would hit the executor's idempotent short-circuit instead of
  blindly resubmitting.
* A network error while sending the order no longer surfaces as a bare adapter
  exception — it goes through the confirm-before-retry logic described above, and an
  unresolved case flips the shared kill switch, halting further rebalances until
  reviewed.
* The executor's own `DashboardRiskGateApprover` re-checks the risk gate immediately
  before *each individual order* in the batch, in addition to the batch-level check
  `confirm_rebalance` already did before the loop — belt-and-suspenders, not a
  redundant no-op: risk state (in particular the kill switch) could change between the
  batch check and a later order in the same loop, especially once the executor itself
  can flip that switch mid-batch (e.g. if order 1 in a batch ends up ambiguous after a
  network error, order 2 in the same batch is now correctly blocked rather than being
  submitted anyway).

Nothing about the **preview** path changed — `preview_rebalance` still never submits
anything, exactly as before.

## Testing: what was actually run, honestly

Consistent with this project's existing disclosure norm (root `DELIVERY_NOTES.md` §3f:
*"pytest has never actually been executed in this development sandbox"*), the same is
true here, and — specific to this task — stronger than that:

* **`tests/test_execution_order_executor.py`** was written to this project's existing
  conventions (`tests/conftest.py` fixtures, `pytest-asyncio`'s `asyncio_mode = "auto"`)
  and covers: a normal full fill; idempotent resubmission with the same `decision_id`
  (asserting `place_order` is called exactly once); a submit-timeout where the order
  actually reached the exchange (asserting no duplicate submission); a submit-timeout
  where the order genuinely never reached the exchange (asserting exactly one safe
  retry); a partial fill with the poll budget exhausted (asserting the fill delta is
  recorded as a trade and the order is correctly left `PARTIALLY_FILLED`, not assumed
  filled or canceled); a cancel raced against a fill that completed first (asserting the
  real terminal state is returned, not an error); a risk-gate rejection (asserting
  `place_order` is never called); and a reconciliation discrepancy (asserting the kill
  switch flips) plus a clean first run (asserting it does not).
* **This was checked with `ast.parse()`** for every file in this delivery (syntax
  validity only) and with careful manual trace-through of
  `execution/order_executor.py`'s actual branches against
  `exchange_interface/mock_adapter/mock_trading.py`'s actual behavior and
  `exchange_interface/errors.py`'s actual exception hierarchy.
* **It was NOT executed.** This sandbox's Python execution tool blocks `sys.path`
  mutation, `sys.modules` mutation, and `importlib` outright (confirmed directly while
  building this delivery — each raises a `PermissionError`/`ImportError` from the
  sandbox's own restriction layer, not from this project's code). Since this project's
  packages (`core`, `exchange_interface`, `execution`, `strategy`, `risk`,
  `web_dashboard`) are siblings on disk and not installed, **no mechanism in this
  sandbox can make `import core.order` (or any cross-package import in this project)
  resolve at all** — this is true independent of `pytest`; a bare `import` statement
  fails the same way. `sqlalchemy` is also not installed in this sandbox (confirmed:
  `ModuleNotFoundError: No module named 'sqlalchemy'`), which is exactly why
  `execution/storage.py` uses raw `sqlite3` instead, mirroring
  `web_dashboard/backend/db.py`'s own already-documented reason for the same choice.

**Update for this delivery's trades-table fix**: unlike the rest of this package,
the core logic of this specific fix (`_poll_until_settled_or_return`'s new
zero-baseline delta recording, `execution.storage.insert_trade`'s corrected SQL, and
`ensure_schema()`'s corrected index-creation order) WAS actually, numerically executed
in this sandbox pass -- not merely traced by eye. Following the exact same
dependency-stripped technique `tests/test_multi_strategy_exposure.py` already used
(stand-in `Order`/`Trade`/`Symbol`/`Timestamp`/`Position` dataclasses matching the real
ones field-for-field, the real `execution/storage.py` and the real
`_record_fill_delta`/`_poll_until_settled_or_return` method bodies copied verbatim and
exec'd against a real `sqlite3.connect(":memory:")`, plus a minimal mock adapter
mirroring `mock_trading.py`'s actual immediate-fill/partial-fill behavior), this pass
confirmed, by running the code and asserting on its output:

* an order that fills instantly (mock adapter's default) now produces exactly one
  `trades` row matching its full filled quantity (previously: zero, and -- separately
  confirmed -- `insert_trade`'s SQL was syntactically broken and would have raised
  `sqlite3.OperationalError` on any invocation, which is itself *why* nothing ever
  caught the missing-row gap in this sandbox: the broken path was simply never
  reached);
* polling the same already-terminal order twice (simulating a retried idempotent
  check) still produces exactly one `trades` row, not two;
* an order that arrives already `PARTIALLY_FILLED` (not just already `FILLED`) also
  gets its initial fill amount recorded as a trade, in addition to any later
  polling-observed deltas;
* `ensure_schema()` now succeeds against a brand-new, empty SQLite database (it
  unconditionally raised `sqlite3.OperationalError: no such column:
  strategy_instance_id` before this pass's fix -- confirmed by executing the exact,
  unmodified `_SCHEMA` script directly), and still succeeds, with the expected
  columns and indexes, against a simulated pre-multi-strategy legacy database;
* `execution/position_aggregator.py`'s existing aggregation behavior
  (`aggregate_account_positions`/`aggregate_strategy_positions`) is unaffected by any
  of the above -- re-run against the schema-fixed storage module with the same
  `tests/test_multi_strategy_exposure.py` seeding pattern, it produces the same
  results as before.

This is still not the same thing as a real `pytest` run in this project's own
environment, and the exact same caveat below applies to every other test in this
package (including the two new ones added for this fix,
`test_instant_fill_records_a_trade_row` and
`test_repeated_idempotent_check_does_not_duplicate_trade_row`, which exercise
`SqliteOrderExecutor.execute()`'s full pipeline -- idempotency key generation, risk
approval, `place_order` retry logic, and more -- none of which was re-implemented or
executed in this stripped-down harness, only the specific trade-recording methods
were). Re-run `pytest tests/ -v` in a real environment to get the authoritative
result for all of it.

**Do not treat any test in this package as passing until someone actually runs**
`pytest tests/test_execution_order_executor.py -v` **in an environment with this
project's dependencies installed.** Treat every "this should work because..." sentence
in this README the same way the root `DELIVERY_NOTES.md` asks you to treat its own
claims: as reviewed-by-construction, not proven-by-execution.

## Known limitations / risks requiring human review

1. **No cross-process locking around `execute()`/`cancel_with_retry()`.** Each call
   opens its own `sqlite3.connect()` (default 5s busy-timeout) and closes it at the end
   of the call; two executors (or an executor and a `Reconciler` pass) running
   concurrently against the same `client_order_id` is not explicitly guarded against
   beyond that default timeout. For a single-process deployment issuing one decision at
   a time (the `web_dashboard` wiring in this delivery) this is not exercised; a
   multi-process or highly concurrent deployment should add explicit locking (e.g. a
   SQLite `BEGIN IMMEDIATE` transaction around the read-then-write idempotency check) before
   relying on this.
2. **Retry/backoff numbers are tuned for the mock adapter and tests, not a real
   exchange.** `ExecutorConfig`'s defaults (`initial_backoff_seconds=0.1`,
   `max_backoff_seconds=2.0`, a handful of retry/poll attempts) are fast enough to keep
   tests quick; a real deployment must widen these to match the target exchange's real
   latency and rate limits (see `adapters/<exchange>/README.md` for that exchange's
   documented timing) before going anywhere near testnet, let alone mainnet.
3. **Fill reconciliation is order-state-only, not an independent fills ledger** — see
   "Known limitation" under Reconciliation above.
4. **Synthetic trade records have no real fee data.** `_record_fill_delta` sets `fee=0`
   because `TradingInterface.get_order()`/`Order` carries no fee field at all — a real
   P&L calculation must not treat this `fee` column as accurate for orders that went
   through this executor.
5. **A `REJECTED` decision never auto-retries** even if the condition that caused the
   rejection (e.g. the kill switch) has since cleared — see "Idempotency" point 4 above.
   This is the conservative choice this delivery's objective explicitly asked for
   ("宁可保守...也不要为了简化逻辑而引入重复下单的风险"), but it does mean an operator
   clearing a kill switch must also ensure the *next* rebalance/strategy pass mints
   fresh `decision_id`s (which `rebalance_service` does automatically, since each
   `confirm_rebalance` call has a fresh `request_id`) rather than expecting an old,
   already-rejected decision to resume on its own.
6. **The ambiguous-order path is deliberately drastic:** any submit-time network error
   that cannot be resolved by a confirmation query halts *all* new submissions via the
   shared kill switch, not just the affected symbol/decision. This was a deliberate
   choice to err toward safety per the objective's explicit instruction, but it means a
   single transient, hard-to-diagnose network blip can pause an entire trading process
   until a human intervenes — there is no automatic "only pause this symbol" granularity
   in this delivery.
7. **This package has never been exercised against any adapter other than the mock
   one.** Real exchange adapters' own documented risk areas (root `DELIVERY_NOTES.md`
   §3c: order-status-machine mappings are documentation-derived, never
   lifecycle-verified against a live account) apply fully here too — this executor's
   correctness against Binance/Bybit/Hyperliquid inherits every caveat already on file
   for those adapters, on top of everything above.
