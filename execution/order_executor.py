"""Concrete OrderExecutor: idempotent submission, partial-fill handling, timeout-safe
retries, and cancel-with-retry -- see execution/README.md for the full lifecycle
description, idempotency guarantees, and known limitations.

Multi-strategy account-wide risk data (see ``strategy/MULTI_STRATEGY_DESIGN.md``
\u00a72.3/\u00a75 and ``execution/position_aggregator.py``): ``execute()`` now queries
``execution.position_aggregator.aggregate_account_positions`` immediately before every
risk approval and feeds the result into ``positions_by_symbol``, so
``risk.general_risk_gate.AccountNotionalLimitRule`` always sees the TRUE, merged,
cross-strategy-instance exposure -- no caller has to (or can) leave this field empty.
"""
from __future__ import annotations

import asyncio
import dataclasses
import logging
import sqlite3
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path

from core.order import Order, OrderStatus
from core.timestamp import Timestamp
from core.trade import Trade
from exchange_interface.common.backoff import ReconnectBackoff
from exchange_interface.errors import (
    AuthenticationError,
    ExchangeError,
    InsufficientBalanceError,
    InvalidOrderParamsError,
    InvalidSymbolError,
    NetworkError,
    OrderNotFoundError,
    RateLimitError,
)
from exchange_interface.trading_interface import TradingInterface
from execution import kill_switch as execution_kill_switch
from execution import position_aggregator
from execution import storage as execution_storage
from execution.idempotency import DeterministicIdempotencyKeyGenerator
from execution.interfaces import ExecutionResult, IdempotencyKeyGenerator, OrderExecutor
from execution.risk_gate import RiskApprovalContext, RiskApprover
from notifications.base import EventType, Severity
from notifications.config import get_dispatcher
from observability.latency import Stage, default_tracker
from strategy.interfaces import OrderIntent

logger = logging.getLogger(__name__)


@dataclass
class ExecutorConfig:
    """Tunables for :class:`SqliteOrderExecutor`. Defaults are deliberately small/fast,
    suited to tests and the mock adapter -- a real deployment against a live exchange
    should widen ``max_backoff_seconds``/poll counts to match that exchange's real
    latency, per ``execution/README.md``'s "known limitations" section.
    """

    exchange: str

    max_submit_attempts: int = 3
    """Attempts at *sending* place_order for one decision, not counting the
    timeout-confirmation queries that happen between attempts (see below)."""

    max_confirm_query_attempts: int = 3
    """How many times to retry *querying* get_order() after a submit hit a network
    error, before giving up and reporting the outcome as genuinely unknown."""

    max_poll_attempts: int = 5
    """How many times to poll get_order() waiting for a PARTIALLY_FILLED order to
    reach a terminal state before execute() returns control to the caller."""

    initial_backoff_seconds: float = 0.1
    max_backoff_seconds: float = 2.0

    cancel_remainder_on_poll_exhausted: bool = False
    """If True, execute() cancels the unfilled remainder of an order that is still
    PARTIALLY_FILLED after max_poll_attempts; if False (default), it returns control
    with the order left open on the exchange for the caller to decide. Conservative
    default: this module never cancels an order the caller didn't ask it to cancel,
    unless explicitly opted in."""

    serialize_cross_instance: bool = True
    """When True (the default, recommended for any deployment that may run more than
    one strategy instance against the same account -- see
    ``strategy/MULTI_STRATEGY_DESIGN.md`` "并发/TOCTOU"), ``execute()`` issues
    ``BEGIN IMMEDIATE`` around its synchronous risk-check section (committed together
    with a write-ahead NEW draft row before any awaited network call), acquiring a cross-process write lock for the risk-check-and-first-persist critical
    section so two concurrent ``execute()`` calls (from two different strategy
    instances, possibly in two different processes) can never both read pre-trade
    account state and both pass the risk gate before either one's result is
    persisted. Set to False only for tests/benchmarks that intentionally run a single
    strategy instance and want to avoid the lock's serialization overhead."""


class SqliteOrderExecutor(OrderExecutor):
    """Submits :class:`~strategy.interfaces.OrderIntent`\\ s through a
    :class:`~exchange_interface.trading_interface.TradingInterface`, with:

    * a mandatory risk-approval step before every submission (``risk_approver``),
    * idempotent, deterministic ``client_order_id`` generation + a local-storage
      short-circuit so a retried decision never blindly re-sends ``place_order``,
    * timeout-safe retries: a network error during submission always triggers a
      confirmation *query* before any resubmission is attempted, never a blind retry,
    * partial-fill polling with synthetic fill-delta trade recording,
    * persistence of every outcome -- success, rejection, timeout, or unresolved -- to
      the shared SQLite ``orders``/``trades`` tables (``execution/storage.py``).
    """

    def __init__(
        self,
        trading: TradingInterface,
        *,
        db_path: Path | str,
        risk_approver: RiskApprover,
        config: ExecutorConfig,
        idempotency: IdempotencyKeyGenerator | None = None,
    ) -> None:
        super().__init__(trading)
        self._db_path = Path(db_path)
        self._risk_approver = risk_approver
        self._config = config
        self._idempotency = idempotency or DeterministicIdempotencyKeyGenerator()
        # Per-client_order_id in-process locks: the SQLite write lock is no longer held
        # across awaited network calls, so this prevents two concurrent execute() calls
        # for the same decision from interleaving their submissions in one process.
        self._order_locks: dict[str, asyncio.Lock] = {}

    def _lock_for(self, client_order_id: str) -> asyncio.Lock:
        lock = self._order_locks.get(client_order_id)
        if lock is None:
            lock = self._order_locks[client_order_id] = asyncio.Lock()
        return lock

    @staticmethod
    def _end_txn(conn: sqlite3.Connection) -> None:
        """Commit any open (e.g. BEGIN IMMEDIATE) transaction so no SQLite write lock
        is ever held across an awaited network call."""
        if conn.in_transaction:
            conn.commit()

    def _begin_serialized(self, conn: sqlite3.Connection) -> None:
        if self._config.serialize_cross_instance and not conn.in_transaction:
            conn.execute("BEGIN IMMEDIATE")

    # -- helpers --------------------------------------------------------------------

    def _new_backoff(self) -> ReconnectBackoff:
        return ReconnectBackoff(
            initial_seconds=self._config.initial_backoff_seconds,
            max_seconds=self._config.max_backoff_seconds,
        )

    def _build_draft_order(self, intent: OrderIntent, client_order_id: str) -> Order:
        return Order(
            client_order_id=client_order_id,
            symbol=intent.symbol,
            side=intent.side,
            order_type=intent.order_type,
            quantity=intent.quantity,
            price=intent.price,
            time_in_force=intent.time_in_force,
            reduce_only=intent.reduce_only,
        )

    @staticmethod
    def _order_to_intent(order: Order) -> OrderIntent:
        return OrderIntent(
            symbol=order.symbol,
            side=order.side,
            order_type=order.order_type,
            quantity=order.quantity,
            price=order.price,
            time_in_force=order.time_in_force,
            reduce_only=order.reduce_only,
        )

    def _record_fill_delta(
        self,
        conn: sqlite3.Connection,
        order: Order,
        delta: Decimal,
        *,
        exchange: str,
        strategy_instance_id: str | None = None,
    ) -> None:
        """Record a synthetic Trade for a newly-observed fill-quantity increase.

        Known limitation (see execution/README.md): ``TradingInterface`` exposes fill
        state only through ``Order.filled_quantity``/``average_fill_price``, not a
        separate per-fill trade-history endpoint (no fee breakdown, no per-fill price
        when a market order fills across multiple price levels). The trade recorded
        here is therefore a *derived* approximation (price = the order's cumulative
        average fill price, fee = 0, maker/taker unknown), not an independently
        exchange-reported fill. The ``trade_id`` is deterministic
        (``f"{client_order_id}:fill:{cumulative_filled_quantity}"``) specifically so
        recording the same observed delta twice (e.g. two polls that both see the same
        new cumulative quantity because nothing changed in between) is a safe,
        idempotent no-op via ``execution.storage.insert_trade``'s ``INSERT OR IGNORE``.
        """
        if delta <= 0:
            return
        trade = Trade(
            trade_id=f"{order.client_order_id}:fill:{order.filled_quantity}",
            client_order_id=order.client_order_id,
            exchange_order_id=order.exchange_order_id,
            symbol=order.symbol,
            side=order.side,
            price=order.average_fill_price or Decimal("0"),
            quantity=delta,
            fee=Decimal("0"),
            fee_asset=order.symbol.quote,
            timestamp=Timestamp.now(),
            is_maker=False,
        )
        execution_storage.insert_trade(conn, trade, exchange=exchange, strategy_instance_id=strategy_instance_id)

    async def _confirm_after_network_error(
        self,
        conn: sqlite3.Connection,
        symbol,
        client_order_id: str,
        *,
        exchange: str,
        strategy_instance_id: str | None = None,
    ) -> Order | bool | None:
        """After a submission attempt raised a NetworkError (including a timeout), find
        out what actually happened before deciding whether to retry.

        Returns:
            The live ``Order`` if the exchange confirms it exists (submission in fact
                succeeded despite the error -- do not resubmit).
            ``False`` if the exchange confirms no such order exists
                (``OrderNotFoundError`` -- safe to retry submission).
            ``None`` if the confirmation queries themselves kept failing within budget
                -- the outcome is genuinely unknown; the caller must NOT resubmit.
        """
        backoff = self._new_backoff()
        for attempt in range(1, self._config.max_confirm_query_attempts + 1):
            try:
                order = await self._trading.get_order(symbol, client_order_id=client_order_id)
                execution_storage.upsert_order(conn, order, exchange=exchange, strategy_instance_id=strategy_instance_id)
                return order
            except OrderNotFoundError:
                return False
            except RateLimitError as exc:
                if attempt == self._config.max_confirm_query_attempts:
                    return None
                delay = exc.retry_after_seconds if exc.retry_after_seconds is not None else backoff.next_delay()
                await asyncio.sleep(delay)
            except NetworkError:
                if attempt == self._config.max_confirm_query_attempts:
                    return None
                await asyncio.sleep(backoff.next_delay())
        return None

    async def _poll_until_settled_or_return(
        self,
        conn: sqlite3.Connection,
        order: Order,
        *,
        exchange: str,
        strategy_instance_id: str | None = None,
    ) -> ExecutionResult:
        """If ``order`` is PARTIALLY_FILLED, poll get_order() -- recording any fill-quantity
        increase as a synthetic Trade row (see ``_record_fill_delta``'s docstring for why
        this is an approximation, not an independent fills feed) -- until it reaches a
        terminal state or the poll budget is exhausted. If ``order`` is already terminal,
        record any final delta and return immediately.

        FIXED (previously a confirmed gap -- see ``execution/README.md`` and
        ``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a75 for the historical record): this
        function used to initialize its delta baseline from ``order.filled_quantity``
        itself, which silently assumed the fill amount ``order`` already carried on
        entry (e.g. a market order the mock adapter -- or any adapter that fills
        synchronously inside ``place_order`` -- marks fully ``FILLED`` before this
        function ever sees it, which is this project's own default test scenario) had
        already been recorded as a ``trades`` row by someone else. Nothing ever did
        that, so any order that arrived here already terminal, or already
        ``PARTIALLY_FILLED`` with a nonzero ``filled_quantity`` set directly by
        ``place_order``'s own response, got **zero** ``trades`` rows for that amount --
        only ``orders.filled_quantity`` was ever reliable. The baseline below now
        always starts at ``Decimal(\"0\")`` instead, so the fill state ``order`` already
        carries on entry -- terminal or not -- is recorded exactly like any other
        observed delta, via the same deterministic, idempotent ``trade_id`` scheme
        (``f\"{client_order_id}:fill:{cumulative_filled_quantity}\"``, see
        ``_record_fill_delta``): re-entering this function later for the same order at
        the same cumulative ``filled_quantity`` (e.g. the idempotent short-circuit path
        in ``execute()`` refreshing a still-open order that made no further progress)
        recomputes the same trade_id and is a safe ``INSERT OR IGNORE`` no-op, never a
        duplicate ledger entry.
        """
        last_recorded_filled = Decimal("0")
        current = order

        # Record whatever fill amount `current` already carries on entry -- covers both
        # "arrived already terminal" (immediate full fill) and "arrived
        # PARTIALLY_FILLED with filled_quantity already > 0" (place_order's own
        # response reported a partial fill before any polling happened) uniformly,
        # before ever checking is_terminal.
        initial_delta = current.filled_quantity - last_recorded_filled
        if initial_delta > 0:
            self._record_fill_delta(conn, current, initial_delta, exchange=exchange, strategy_instance_id=strategy_instance_id)
            last_recorded_filled = current.filled_quantity

        if current.is_terminal:
            return ExecutionResult(intent=self._order_to_intent(current), order=current)

        backoff = self._new_backoff()
        for _ in range(self._config.max_poll_attempts):
            await asyncio.sleep(backoff.next_delay())
            try:
                current = await self._trading.get_order(current.symbol, client_order_id=current.client_order_id)
            except OrderNotFoundError:
                break
            except RateLimitError as exc:
                if exc.retry_after_seconds is not None:
                    await asyncio.sleep(exc.retry_after_seconds)
                continue  # loop head already applies backoff before the next poll
            except ExchangeError as exc:
                # NetworkError or any other transient/unclassified exchange error: keep
                # polling within budget rather than abandoning on one blip.
                logger.warning("poll get_order failed for %s: %s", current.client_order_id, exc)
                continue

            delta = current.filled_quantity - last_recorded_filled
            if delta > 0:
                self._record_fill_delta(conn, current, delta, exchange=exchange, strategy_instance_id=strategy_instance_id)
                last_recorded_filled = current.filled_quantity
            execution_storage.upsert_order(conn, current, exchange=exchange, strategy_instance_id=strategy_instance_id)
            if current.is_terminal:
                break

        if not current.is_terminal and self._config.cancel_remainder_on_poll_exhausted:
            return await self.cancel_with_retry(current)

        return ExecutionResult(intent=self._order_to_intent(current), order=current)

    # -- public API -------------------------------------------------------------------

    async def execute(
        self,
        intent: OrderIntent,
        *,
        decision_id: str | None = None,
        reference_price: Decimal | None = None,
        risk_context: RiskApprovalContext | None = None,
    ) -> ExecutionResult:
        client_order_id = self._idempotency.generate(intent, decision_id=decision_id)
        # See strategy/MULTI_STRATEGY_DESIGN.md: strategy_instance_id travels on
        # risk_context (never a separate parameter) so there is exactly one place a
        # caller sets it, and it is forwarded verbatim into every persisted row below.
        strategy_instance_id = risk_context.strategy_instance_id if risk_context is not None else None

        async with self._lock_for(client_order_id):
            return await self._execute_locked(
                intent,
                client_order_id=client_order_id,
                strategy_instance_id=strategy_instance_id,
                reference_price=reference_price,
                risk_context=risk_context,
            )

    async def _execute_locked(
        self,
        intent: OrderIntent,
        *,
        client_order_id: str,
        strategy_instance_id: str | None,
        reference_price: Decimal | None,
        risk_context: RiskApprovalContext | None,
    ) -> ExecutionResult:
        exchange = self._config.exchange
        # No SQLite write transaction may stay open across an await: the connection is
        # opened WITHOUT an implicit BEGIN IMMEDIATE; the serialized
        # risk-check-and-persist critical section below is fully synchronous and its
        # transaction is committed (with a NEW draft row as a write-ahead record)
        # before the first awaited place_order call.
        with execution_storage.connect(self._db_path) as conn:
            # --- Idempotent short-circuit ------------------------------------------
            # If a local record for this exact client_order_id already exists, this is
            # a retry of a decision we have seen before (same intent + same decision_id
            # -> same deterministic id, see execution/idempotency.py). Never call
            # place_order again blindly -- find out what actually happened to it from
            # the exchange's own point of view first, and only resume submission if it
            # turns out the exchange genuinely never received it.
            existing_row = execution_storage.get_order_row(conn, client_order_id)
            if existing_row is not None:
                local_order = execution_storage.row_to_order(existing_row)
                if local_order.is_terminal:
                    return ExecutionResult(intent=intent, order=local_order)
                try:
                    refreshed = await self._trading.get_order(intent.symbol, client_order_id=client_order_id)
                except OrderNotFoundError:
                    # Local bookkeeping exists but the exchange has no record of it
                    # (e.g. the write-ahead NEW draft of a process that crashed before
                    # place_order). Fall through to normal submission below, still
                    # reusing the same client_order_id -- the exchange's own
                    # clientOrderId dedupe is the final safety net.
                    pass
                except ExchangeError as exc:
                    # Cannot determine the order's live state -- never resubmit blindly.
                    return ExecutionResult(
                        intent=intent,
                        order=local_order,
                        error=f"could not refresh existing order {client_order_id}: {type(exc).__name__}: {exc}",
                    )
                else:
                    execution_storage.upsert_order(conn, refreshed, exchange=exchange, strategy_instance_id=strategy_instance_id)
                    return await self._poll_until_settled_or_return(conn, refreshed, exchange=exchange, strategy_instance_id=strategy_instance_id)

            # Cross-instance serialized critical section (synchronous, no awaits):
            # aggregate positions -> risk approval -> persist outcome/draft -> commit.
            self._begin_serialized(conn)

            # --- Risk approval -------------------------------------------------------
            # Always compute the account-wide, cross-strategy-instance merged position
            # (execution.position_aggregator.aggregate_account_positions) and hand it to
            # the risk approver as positions_by_symbol -- a caller (web_dashboard's
            # rebalance_service.py, observability/diagnostics.py, or any future direct
            # caller) never has to assemble this itself, and can no longer accidentally
            # leave risk.general_risk_gate.AccountNotionalLimitRule blind to another
            # strategy instance's position by forgetting to populate this field. This
            # OVERRIDES whatever positions_by_symbol a caller's risk_context may have set
            # (see strategy/MULTI_STRATEGY_DESIGN.md \u00a72.3/\u00a75): positions_by_symbol must
            # always be the true, freshly-queried account state, never a caller-supplied
            # value that could be stale, partial, or simply forgotten.
            #
            # Fails CLOSED: if the aggregation query itself fails, the order is rejected
            # -- never silently submitted with incomplete/absent position data. This is a
            # new failure mode (previously "no data" meant an empty dict and the rule's
            # own "cannot evaluate" path; now a hard query failure is caught here and
            # turned into an explicit rejection) rather than a new silent-pass path.
            draft = self._build_draft_order(intent, client_order_id)
            try:
                aggregated_positions = position_aggregator.aggregate_account_positions(conn, exchange=exchange)
            except Exception as exc:  # noqa: BLE001 - any aggregation failure must reject, never pass through
                logger.exception("account-wide position aggregation failed for exchange=%s; rejecting order %s", exchange, client_order_id)
                draft.transition_to(OrderStatus.REJECTED)
                draft.rejection_reason = (
                    f"\u98ce\u63a7\uff1a\u65e0\u6cd5\u8ba1\u7b97\u8de8\u7b56\u7565\u5b9e\u4f8b\u7684\u8d26\u6237\u7ea7\u5408\u5e76\u6301\u4ed3"
                    f"\uff08{type(exc).__name__}: {exc}\uff09\uff0c\u4fdd\u5b88\u62d2\u7edd\u4e0b\u5355\u3002"
                )
                execution_storage.upsert_order(conn, draft, exchange=exchange, strategy_instance_id=strategy_instance_id)
                return ExecutionResult(intent=intent, order=draft, error=draft.rejection_reason)

            effective_risk_context = dataclasses.replace(
                risk_context if risk_context is not None else RiskApprovalContext(),
                positions_by_symbol=aggregated_positions,
            )
            if effective_risk_context.strategy_instance_id is not None and not effective_risk_context.strategy_positions_by_symbol:
                # Only auto-fill the per-instance slice when the caller did not already
                # supply one of its own -- unlike positions_by_symbol above, this field is
                # not the account-wide safety-critical ceiling (StrategyAllocationLimitRule
                # is a narrower, per-instance sibling check; see risk/general_risk_gate.py),
                # so a caller that deliberately passed its own instance-scoped view is left
                # alone rather than silently overridden.
                try:
                    strategy_positions = position_aggregator.aggregate_strategy_positions(
                        conn, exchange=exchange, strategy_instance_id=effective_risk_context.strategy_instance_id
                    )
                except Exception as exc:  # noqa: BLE001 - same fail-closed rule as above
                    logger.exception(
                        "per-instance position aggregation failed for exchange=%s instance=%s; rejecting order %s",
                        exchange, effective_risk_context.strategy_instance_id, client_order_id,
                    )
                    draft.transition_to(OrderStatus.REJECTED)
                    draft.rejection_reason = (
                        f"\u98ce\u63a7\uff1a\u65e0\u6cd5\u8ba1\u7b97\u7b56\u7565\u5b9e\u4f8b "
                        f"{effective_risk_context.strategy_instance_id} \u81ea\u8eab\u7684\u6301\u4ed3\u5207\u7247"
                        f"\uff08{type(exc).__name__}: {exc}\uff09\uff0c\u4fdd\u5b88\u62d2\u7edd\u4e0b\u5355\u3002"
                    )
                    execution_storage.upsert_order(conn, draft, exchange=exchange, strategy_instance_id=strategy_instance_id)
                    return ExecutionResult(intent=intent, order=draft, error=draft.rejection_reason)
                effective_risk_context = dataclasses.replace(
                    effective_risk_context, strategy_positions_by_symbol=strategy_positions
                )

            risk_result = self._risk_approver.approve(
                conn, draft, reference_price=reference_price, context=effective_risk_context
            )
            if not risk_result.passed:
                default_tracker.mark(client_order_id, Stage.RISK_APPROVED_TS, passed=False)
                draft.transition_to(OrderStatus.REJECTED)
                draft.rejection_reason = risk_result.reason
                execution_storage.upsert_order(conn, draft, exchange=exchange, strategy_instance_id=strategy_instance_id)
                return ExecutionResult(intent=intent, order=draft, error=risk_result.reason)
            default_tracker.mark(client_order_id, Stage.RISK_APPROVED_TS, passed=True)

            # Write-ahead record: persist the approved draft (status NEW, attributed to
            # strategy_instance_id) and commit -- ending the serialized transaction --
            # BEFORE the first awaited place_order, so the order is visible to other
            # instances' risk checks and to crash recovery, and no lock spans an await.
            execution_storage.upsert_order(conn, draft, exchange=exchange, strategy_instance_id=strategy_instance_id)
            self._end_txn(conn)

            # --- Submission, with timeout/network-safe retry --------------------------
            backoff = self._new_backoff()
            last_error: str | None = None
            for attempt in range(1, self._config.max_submit_attempts + 1):
                try:
                    default_tracker.mark(client_order_id, Stage.ORDER_SUBMITTED_TS)
                    order = await self._trading.place_order(
                        intent.symbol,
                        intent.side,
                        intent.order_type,
                        intent.quantity,
                        price=intent.price,
                        time_in_force=intent.time_in_force,
                        client_order_id=client_order_id,
                        reduce_only=intent.reduce_only,
                    )
                    default_tracker.mark(client_order_id, Stage.EXCHANGE_CONFIRMED_TS)
                    execution_storage.upsert_order(conn, order, exchange=exchange, strategy_instance_id=strategy_instance_id)
                    return await self._poll_until_settled_or_return(conn, order, exchange=exchange, strategy_instance_id=strategy_instance_id)

                except NetworkError as exc:
                    # Covers both a generic transport failure and ExchangeTimeoutError
                    # (a subclass) -- in both cases we sent a request and do not
                    # actually know whether the exchange received/processed it, so the
                    # rule is identical: query before ever considering a resubmission.
                    last_error = f"network error on submit (attempt {attempt}): {exc}"
                    resolved = await self._confirm_after_network_error(
                        conn, intent.symbol, client_order_id, exchange=exchange,
                        strategy_instance_id=strategy_instance_id,
                    )
                    if resolved is False:
                        # Confirmed absent on the exchange: safe to retry submission.
                        await asyncio.sleep(backoff.next_delay())
                        continue
                    if resolved is not None:
                        # The order DOES exist on the exchange despite the error -- the
                        # submission in fact succeeded. Resume as if place_order had
                        # returned normally; no resubmission attempted.
                        return await self._poll_until_settled_or_return(conn, resolved, exchange=exchange, strategy_instance_id=strategy_instance_id)

                    # resolved is None: confirmation queries themselves kept failing.
                    # The outcome is genuinely unknown -- do NOT retry place_order here;
                    # that is exactly the double-submission risk this module exists to
                    # avoid. Surface it loudly instead of guessing either way.
                    ambiguous = self._build_draft_order(intent, client_order_id)
                    ambiguous.rejection_reason = (
                        "AMBIGUOUS: place_order hit a network error and the exchange could "
                        "not be queried afterward to confirm whether the order exists. Not "
                        "resubmitted automatically. Requires manual reconciliation before "
                        "any further action on this symbol."
                    )
                    execution_storage.upsert_order(conn, ambiguous, exchange=exchange, strategy_instance_id=strategy_instance_id)
                    try:
                        get_dispatcher().notify(
                            event_type=EventType.ORDER_AMBIGUOUS,
                            title="\u8ba2\u5355\u72b6\u6001\u4e0d\u786e\u5b9a\uff08\u63d0\u4ea4\u65f6\u7f51\u7edc\u9519\u8bef\u540e\uff09",
                            message=(
                                f"client_order_id={client_order_id} symbol={intent.symbol.canonical} "
                                f"exchange={exchange}: {ambiguous.rejection_reason}"
                            ),
                            severity=Severity.CRITICAL,
                            context={
                                "client_order_id": client_order_id,
                                "symbol": intent.symbol.canonical,
                                "exchange": exchange,
                            },
                        )
                    except Exception:  # noqa: BLE001 - must never affect order execution itself
                        logger.exception(
                            "notification dispatch failed for ambiguous order %s; order state was already persisted",
                            client_order_id,
                        )
                    execution_storage.append_reconciliation_log(
                        conn,
                        exchange=exchange,
                        at_ms=Timestamp.now().epoch_ms,
                        discrepancies=[
                            {
                                "type": "ambiguous_order_after_network_error",
                                "client_order_id": client_order_id,
                                "symbol_canonical": intent.symbol.canonical,
                                "detail": ambiguous.rejection_reason,
                            }
                        ],
                        triggered_halt=True,
                    )
                    execution_kill_switch.set_halted(
                        conn,
                        True,
                        reason=(
                            f"order {client_order_id} left in an unknown state after a "
                            "submit-time network error; new submissions paused pending review"
                        ),
                    )
                    return ExecutionResult(intent=intent, order=ambiguous, error=ambiguous.rejection_reason)

                except RateLimitError as exc:
                    last_error = f"rate limited (attempt {attempt}): {exc}"
                    delay = exc.retry_after_seconds if exc.retry_after_seconds is not None else backoff.next_delay()
                    await asyncio.sleep(delay)
                    continue

                except (InvalidOrderParamsError, InvalidSymbolError, InsufficientBalanceError, AuthenticationError) as exc:
                    # Non-retryable: the exchange understood and definitively rejected
                    # the request (or auth itself is broken) -- resubmitting identical
                    # parameters cannot succeed.
                    rejected = self._build_draft_order(intent, client_order_id)
                    rejected.transition_to(OrderStatus.REJECTED)
                    rejected.rejection_reason = str(exc)
                    execution_storage.upsert_order(conn, rejected, exchange=exchange, strategy_instance_id=strategy_instance_id)
                    return ExecutionResult(intent=intent, order=rejected, error=str(exc))

                except ExchangeError as exc:
                    # Any other, unclassified exchange error -- the request was
                    # definitely answered (just not favorably), so unlike the
                    # NetworkError branch it is safe to just retry with backoff a
                    # bounded number of times without needing a confirmation query
                    # first.
                    last_error = f"exchange error (attempt {attempt}): {exc}"
                    await asyncio.sleep(backoff.next_delay())
                    continue

            exhausted = self._build_draft_order(intent, client_order_id)
            exhausted.transition_to(OrderStatus.REJECTED)
            exhausted.rejection_reason = f"submission retries exhausted: {last_error}"
            execution_storage.upsert_order(conn, exhausted, exchange=exchange, strategy_instance_id=strategy_instance_id)
            return ExecutionResult(intent=intent, order=exhausted, error=exhausted.rejection_reason)

    async def cancel_with_retry(self, order: Order, *, max_attempts: int = 3) -> ExecutionResult:
        exchange = self._config.exchange
        backoff = self._new_backoff()
        current = order

        with execution_storage.connect(self._db_path) as conn:
            for attempt in range(1, max_attempts + 1):
                try:
                    canceled = await self._trading.cancel_order(current.symbol, client_order_id=current.client_order_id)
                    execution_storage.upsert_order(conn, canceled, exchange=exchange)
                    return ExecutionResult(intent=self._order_to_intent(canceled), order=canceled)

                except OrderNotFoundError:
                    # Per execution/interfaces.py's own guidance: an order that is
                    # already terminal (filled/canceled/rejected/expired) raises
                    # OrderNotFoundError on cancel -- this is the "order already fully
                    # filled, so the cancel is rejected" race explicitly called out in
                    # this delivery's objective, not a failure. Query to find out which
                    # terminal state it actually ended in, so the caller gets the real
                    # answer rather than the stale pre-cancel order.
                    try:
                        latest = await self._trading.get_order(current.symbol, client_order_id=current.client_order_id)
                        execution_storage.upsert_order(conn, latest, exchange=exchange)
                        return ExecutionResult(intent=self._order_to_intent(latest), order=latest)
                    except OrderNotFoundError:
                        return ExecutionResult(intent=self._order_to_intent(current), order=current)

                except NetworkError:
                    # Same "don't assume" rule as submission: check live state before
                    # retrying the cancel, in case it filled/canceled already during the
                    # network blip.
                    try:
                        latest = await self._trading.get_order(current.symbol, client_order_id=current.client_order_id)
                        execution_storage.upsert_order(conn, latest, exchange=exchange)
                        if latest.is_terminal:
                            return ExecutionResult(intent=self._order_to_intent(latest), order=latest)
                        current = latest
                    except OrderNotFoundError:
                        return ExecutionResult(intent=self._order_to_intent(current), order=current)
                    except NetworkError:
                        pass  # the confirmation query also failed; fall through to backoff + retry
                    await asyncio.sleep(backoff.next_delay())
                    continue

                except RateLimitError as exc:
                    delay = exc.retry_after_seconds if exc.retry_after_seconds is not None else backoff.next_delay()
                    await asyncio.sleep(delay)
                    continue

                except ExchangeError:
                    await asyncio.sleep(backoff.next_delay())
                    continue

            return ExecutionResult(
                intent=self._order_to_intent(current),
                order=current,
                error=f"cancel retries exhausted for order {current.client_order_id}",
            )
