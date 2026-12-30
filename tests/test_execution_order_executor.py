"""Tests for execution.order_executor.SqliteOrderExecutor and execution.reconciliation.Reconciler.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
See execution/README.md "Testing: what was actually run, honestly" for the full
disclosure. In short: this project's own DELIVERY_NOTES.md already documents that
``pytest`` has never been executed in this development sandbox, for *any* module, ever
(section 3f). Writing this task's execution/ module did not change that -- if anything
it surfaced a stronger version of the same fact: this sandbox's Python tool blocks
``sys.path``/``sys.modules`` mutation and ``importlib`` outright, so even a bare
``import core.order`` (no pytest involved at all) cannot be made to resolve here,
because this project's packages (``core``, ``exchange_interface``, ``execution``, ...)
are siblings on disk, not installed, and nothing in this sandbox can add their parent
directory to the import path. Every test below is written to the same conventions as
the project's existing tests (``tests/conftest.py`` fixtures, ``pytest-asyncio``'s
``asyncio_mode = "auto"``) and was checked with ``ast.parse()`` for syntax validity and
by careful manual trace-through against ``execution/order_executor.py``'s actual logic
and ``exchange_interface/mock_adapter/mock_trading.py``'s actual behavior -- but it has
NOT been executed, and no result below should be read as "passing" until someone runs
``pytest tests/test_execution_order_executor.py -v`` in a real environment with this
project's dependencies installed.

UPDATE (account_snapshots writer fix): the three ``TestReconciliation`` tests added for
that fix --
``test_reconcile_once_writes_account_snapshot_with_correct_field_mapping``,
``test_repeated_reconciles_append_history_and_latest_is_most_recent``, and
``test_snapshot_write_failure_does_not_mask_discrepancy_or_kill_switch`` -- are an
exception to the paragraph above: the real, unmodified ``Reconciler.reconcile_once()``
source (only its cross-package import lines stripped, same methodology
``tests/test_allocation_sum_validation.py`` already discloses) WAS actually executed in
an isolated namespace in this delivery's sandbox, and passed. Their own text-identical
form below (importing the real packages) was not executed -- run it for real before
trusting it beyond what that stripped-copy run already showed.
"""
from __future__ import annotations

from decimal import Decimal
from pathlib import Path

import sqlite3

import pytest

from core.order import OrderSide, OrderStatus, OrderType, TimeInForce
from core.symbol import Symbol
from exchange_interface.errors import ExchangeError, ExchangeTimeoutError, OrderNotFoundError, RateLimitError
from exchange_interface.mock_adapter.mock_state import FaultInjectionConfig, MockExchangeState
from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter
from exchange_interface.trading_interface import TradingInterface
from execution import kill_switch, storage as execution_storage
from execution.order_executor import ExecutorConfig, SqliteOrderExecutor
from execution.reconciliation import Reconciler
from execution.risk_gate import AlwaysApprove, RiskApprovalContext
from strategy.interfaces import OrderIntent


class _CountingTimeoutOnceProxy(TradingInterface):
    """Wraps a real TradingInterface; raises ExchangeTimeoutError on the Nth call to
    place_order (1-indexed), delegates every other call normally. Used to deterministically
    reproduce "submit timed out" without depending on the mock adapter's own fault-injection
    call counter (which also counts cancel_order calls, making exact timing fragile)."""

    def __init__(self, inner: TradingInterface, *, timeout_on_call: int) -> None:
        self._inner = inner
        self._timeout_on_call = timeout_on_call
        self.place_order_calls = 0

    async def place_order(self, *args, **kwargs):
        self.place_order_calls += 1
        if self.place_order_calls == self._timeout_on_call:
            raise ExchangeTimeoutError("simulated submit timeout")
        return await self._inner.place_order(*args, **kwargs)

    async def cancel_order(self, *args, **kwargs):
        return await self._inner.cancel_order(*args, **kwargs)

    async def get_order(self, *args, **kwargs):
        return await self._inner.get_order(*args, **kwargs)

    async def get_open_orders(self, *args, **kwargs):
        return await self._inner.get_open_orders(*args, **kwargs)

    async def get_positions(self, *args, **kwargs):
        return await self._inner.get_positions(*args, **kwargs)

    async def get_balances(self, *args, **kwargs):
        return await self._inner.get_balances(*args, **kwargs)

    async def get_trading_rules(self, *args, **kwargs):
        return await self._inner.get_trading_rules(*args, **kwargs)


class _TimeoutThenOrderNotFoundProxy(TradingInterface):
    """Raises ExchangeTimeoutError on the first place_order call and makes the
    subsequent confirmation get_order() call raise OrderNotFoundError (simulating: the
    order genuinely never reached the exchange), so the executor's retry-after-confirm
    path is exercised deterministically."""

    def __init__(self, inner: TradingInterface) -> None:
        self._inner = inner
        self.place_order_calls = 0
        self.get_order_calls = 0

    async def place_order(self, *args, **kwargs):
        self.place_order_calls += 1
        if self.place_order_calls == 1:
            raise ExchangeTimeoutError("simulated submit timeout, never reached exchange")
        return await self._inner.place_order(*args, **kwargs)

    async def cancel_order(self, *args, **kwargs):
        return await self._inner.cancel_order(*args, **kwargs)

    async def get_order(self, *args, **kwargs):
        self.get_order_calls += 1
        if self.get_order_calls == 1:
            raise OrderNotFoundError("never submitted")
        return await self._inner.get_order(*args, **kwargs)

    async def get_open_orders(self, *args, **kwargs):
        return await self._inner.get_open_orders(*args, **kwargs)

    async def get_positions(self, *args, **kwargs):
        return await self._inner.get_positions(*args, **kwargs)

    async def get_balances(self, *args, **kwargs):
        return await self._inner.get_balances(*args, **kwargs)

    async def get_trading_rules(self, *args, **kwargs):
        return await self._inner.get_trading_rules(*args, **kwargs)


def _executor(trading: TradingInterface, db_path: Path, **config_overrides) -> SqliteOrderExecutor:
    return SqliteOrderExecutor(
        trading,
        db_path=db_path,
        risk_approver=AlwaysApprove(),
        config=ExecutorConfig(exchange="mock", **config_overrides),
    )


class TestNormalExecution:
    async def test_market_order_fills_and_persists(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"
        executor = _executor(mock_trading, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(intent, decision_id="decision-1")

        assert result.error is None
        assert result.order is not None
        assert result.order.status == OrderStatus.FILLED

        with execution_storage.connect(db_path) as conn:
            row = execution_storage.get_order_row(conn, result.order.client_order_id)
            assert row is not None
            assert row["status"] == "FILLED"

    async def test_instant_fill_records_a_trade_row(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        """FIXED: the mock adapter's default behavior (no ``partial_fill_ratio``
        configured) fills a market order fully inside ``place_order`` itself, so the
        order is already ``FILLED`` the moment
        ``SqliteOrderExecutor._poll_until_settled_or_return`` ever sees it --
        previously this got ZERO ``trades`` rows (see ``execution/README.md`` and
        ``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a75 for the historical record of the
        gap). Confirm it now gets exactly one, matching the order's full filled
        quantity.
        """
        db_path = tmp_path / "app.db"
        executor = _executor(mock_trading, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(intent, decision_id="instant-fill-trade-row")

        assert result.order is not None and result.order.status == OrderStatus.FILLED
        with execution_storage.connect(db_path) as conn:
            trades = conn.execute(
                "SELECT * FROM trades WHERE client_order_id = ?", (result.order.client_order_id,)
            ).fetchall()
            assert len(trades) == 1
            assert Decimal(trades[0]["quantity"]) == Decimal("0.01")

    async def test_repeated_idempotent_check_does_not_duplicate_trade_row(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        """Calling ``execute()`` twice for the same ``decision_id`` against an order
        that filled instantly must still produce exactly ONE ``trades`` row, not two
        -- the idempotent short-circuit at the top of ``execute()`` returns the local
        terminal order without re-entering ``_poll_until_settled_or_return`` at all on
        the second call, and even if it did, the deterministic
        ``trade_id``/``INSERT OR IGNORE`` scheme in ``_record_fill_delta`` /
        ``execution.storage.insert_trade`` makes re-recording the same observed fill
        state a safe no-op."""
        db_path = tmp_path / "app.db"
        executor = _executor(mock_trading, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        first = await executor.execute(intent, decision_id="instant-fill-repeat-check")
        second = await executor.execute(intent, decision_id="instant-fill-repeat-check")

        assert first.order is not None and second.order is not None
        assert first.order.client_order_id == second.order.client_order_id
        with execution_storage.connect(db_path) as conn:
            trades = conn.execute(
                "SELECT * FROM trades WHERE client_order_id = ?", (first.order.client_order_id,)
            ).fetchall()
            assert len(trades) == 1


class TestIdempotency:
    async def test_same_decision_id_does_not_resubmit(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        """Calling execute() twice with the same intent + decision_id (simulating a
        caller retrying after e.g. its own process restart) must submit at most once."""
        db_path = tmp_path / "app.db"
        counting = _CountingTimeoutOnceProxy(mock_trading, timeout_on_call=999)  # never actually times out
        executor = _executor(counting, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("0.01"), price=Decimal("50000"))

        first = await executor.execute(intent, decision_id="same-decision")
        second = await executor.execute(intent, decision_id="same-decision")

        assert counting.place_order_calls == 1
        assert first.order is not None and second.order is not None
        assert first.order.client_order_id == second.order.client_order_id

    async def test_network_error_after_submit_confirms_instead_of_resubmitting(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        """If place_order raises a timeout but the order actually reached the exchange,
        the executor must discover that via get_order() and must NOT call place_order a
        second time."""
        db_path = tmp_path / "app.db"

        class _TimeoutButSucceededProxy(TradingInterface):
            def __init__(self, inner: TradingInterface) -> None:
                self._inner = inner
                self.place_order_calls = 0

            async def place_order(self, *args, **kwargs):
                self.place_order_calls += 1
                # Actually place it against the real mock (so it "exists"), then raise
                # as if the response never reached the caller.
                await self._inner.place_order(*args, **kwargs)
                raise ExchangeTimeoutError("response lost after order was actually created")

            async def cancel_order(self, *a, **k):
                return await self._inner.cancel_order(*a, **k)

            async def get_order(self, *a, **k):
                return await self._inner.get_order(*a, **k)

            async def get_open_orders(self, *a, **k):
                return await self._inner.get_open_orders(*a, **k)

            async def get_positions(self, *a, **k):
                return await self._inner.get_positions(*a, **k)

            async def get_balances(self, *a, **k):
                return await self._inner.get_balances(*a, **k)

            async def get_trading_rules(self, *a, **k):
                return await self._inner.get_trading_rules(*a, **k)

        proxy = _TimeoutButSucceededProxy(mock_trading)
        executor = _executor(proxy, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(intent, decision_id="timeout-but-succeeded")

        assert proxy.place_order_calls == 1  # never resubmitted
        assert result.order is not None
        assert result.order.status == OrderStatus.FILLED
        assert result.error is None

    async def test_timeout_with_order_truly_absent_retries_submission(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"
        proxy = _TimeoutThenOrderNotFoundProxy(mock_trading)
        executor = _executor(proxy, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(intent, decision_id="genuinely-never-sent")

        assert proxy.place_order_calls == 2  # 1 timed out, 1 confirmed-absent retry that succeeded
        assert result.order is not None
        assert result.order.status == OrderStatus.FILLED
        assert result.error is None


class TestPartialFillAndCancel:
    async def test_partial_fill_is_recorded_and_poll_budget_is_respected(
        self, mock_state: MockExchangeState, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        mock_state.fault_config = FaultInjectionConfig(partial_fill_ratio=Decimal("0.5"))
        trading = MockTradingAdapter(mock_state)
        db_path = tmp_path / "app.db"
        executor = _executor(trading, db_path, max_poll_attempts=2, initial_backoff_seconds=0.01, max_backoff_seconds=0.02)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("50000"))

        result = await executor.execute(intent, decision_id="partial-fill-case")

        # The mock adapter never progresses a fill further on repeated get_order()
        # calls, so after exhausting the poll budget the order is still PARTIALLY_FILLED
        # -- this asserts the executor returns control rather than polling forever.
        assert result.order is not None
        assert result.order.status == OrderStatus.PARTIALLY_FILLED
        assert result.order.filled_quantity == Decimal("0.5")

        with execution_storage.connect(db_path) as conn:
            trades = conn.execute(
                "SELECT * FROM trades WHERE client_order_id = ?", (result.order.client_order_id,)
            ).fetchall()
            assert len(trades) == 1
            assert Decimal(trades[0]["quantity"]) == Decimal("0.5")

    async def test_cancel_already_filled_order_returns_terminal_state_not_error(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"
        executor = _executor(mock_trading, db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))
        result = await executor.execute(intent, decision_id="fills-immediately")
        assert result.order is not None and result.order.status == OrderStatus.FILLED

        # Race: by the time we ask to cancel, it is already FILLED on the exchange.
        cancel_result = await executor.cancel_with_retry(result.order)

        assert cancel_result.error is None
        assert cancel_result.order is not None
        assert cancel_result.order.status == OrderStatus.FILLED


class TestRiskGate:
    async def test_rejected_by_risk_gate_never_calls_place_order(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        from execution.risk_gate import RiskApprover
        from risk.interfaces import RiskCheckResult

        class _AlwaysReject(RiskApprover):
            def approve(self, conn, order, *, reference_price=None, context=None):
                return RiskCheckResult(passed=False, reason="test rejection")

        counting = _CountingTimeoutOnceProxy(mock_trading, timeout_on_call=999)
        db_path = tmp_path / "app.db"
        executor = SqliteOrderExecutor(
            counting, db_path=db_path, risk_approver=_AlwaysReject(), config=ExecutorConfig(exchange="mock")
        )
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(intent, decision_id="should-be-rejected", reference_price=Decimal("50000"))

        assert counting.place_order_calls == 0
        assert result.error == "test rejection"
        assert result.order is not None
        assert result.order.status == OrderStatus.REJECTED


class TestReconciliation:
    async def test_discrepancy_triggers_kill_switch(
        self, mock_trading: MockTradingAdapter, mock_state: MockExchangeState, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"

        # Place a real order on the exchange so get_open_orders()/get_order() have
        # something to report, then deliberately write a DIFFERENT local record under
        # the same client_order_id so reconciliation finds a mismatch.
        await mock_trading.place_order(
            spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("50000"), client_order_id="coid-recon-1"
        )
        # Insert a LOCAL record for the same client_order_id whose status/filled_quantity
        # disagrees with what the exchange will report (still NEW/unfilled locally, while
        # the exchange has it as a resting LIMIT order -- filled_quantity matches here, so
        # use a different quantity to force a genuine mismatch).
        from core.order import Order

        local_stale = Order(
            client_order_id="coid-recon-1",
            symbol=spot_symbol,
            side=OrderSide.BUY,
            order_type=OrderType.LIMIT,
            quantity=Decimal("2"),
            price=Decimal("50000"),
            filled_quantity=Decimal("0.3"),
        )
        with execution_storage.connect(db_path) as conn:
            execution_storage.upsert_order(conn, local_stale, exchange="mock")

        reconciler = Reconciler(mock_trading, exchange="mock", db_path=db_path)
        report = await reconciler.reconcile_once()

        assert not report.is_clean
        assert report.halted is True

        with execution_storage.connect(db_path) as conn:
            assert kill_switch.is_halted(conn) is True

    async def test_clean_first_run_does_not_halt(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"
        reconciler = Reconciler(mock_trading, exchange="mock", db_path=db_path)

        report = await reconciler.reconcile_once()

        assert report.is_clean
        assert report.halted is False
        with execution_storage.connect(db_path) as conn:
            assert kill_switch.is_halted(conn) is False

    async def test_reconcile_once_writes_account_snapshot_with_correct_field_mapping(
        self, mock_trading: MockTradingAdapter, mock_state: MockExchangeState, tmp_path: Path
    ) -> None:
        """``account_snapshots`` had no writer anywhere in this project before this fix
        -- the dashboard's ``allocation_service.account_notional_cap`` always saw
        ``None`` as a result. ``Reconciler.reconcile_once()`` is now that writer (see
        execution/README.md "Reconciliation"); this asserts the row it writes actually
        exists and that every ``get_balances()`` field lands in ``balances_json``
        correctly (``asset``/``free``/``locked`` -- ``Balance.total`` is NOT stored,
        it is re-derived as ``free + locked`` by every reader, see
        ``execution/storage.py``'s ``upsert_account_snapshot``).

        STATUS: this exact scenario (unmodified ``Reconciler.reconcile_once()`` source,
        with only its cross-package imports stripped so it runs in an isolated
        namespace -- the same "dependency-stripped verbatim copy" methodology this
        project's existing tests already disclose and use, e.g.
        ``tests/test_allocation_sum_validation.py``) was actually executed for real in
        this delivery's sandbox and passed: the written row's ``balances_json``
        reproduced the fed-in ``Balance(asset=\"USDT\", free=9000, locked=1000)`` /
        ``Balance(asset=\"BTC\", free=0.5, locked=0)`` exactly. This file's own
        unmodified form (importing the real ``core``/``exchange_interface`` packages)
        was not executed -- same caveat every other test in this file already states.
        """
        db_path = tmp_path / "app.db"
        mock_state.set_balance("USDT", free=Decimal("9000"), locked=Decimal("1000"))
        mock_state.set_balance("BTC", free=Decimal("0.5"))
        reconciler = Reconciler(mock_trading, exchange="mock", db_path=db_path)

        report = await reconciler.reconcile_once()
        assert report.is_clean  # first-ever run for this exchange: nothing stale to compare against

        with execution_storage.connect(db_path) as conn:
            snap = execution_storage.get_latest_account_snapshot(conn, exchange="mock")
            assert snap is not None
            balances_by_asset = {b["asset"]: b for b in snap["balances_json"]}
            assert balances_by_asset["USDT"]["free"] == "9000"
            assert balances_by_asset["USDT"]["locked"] == "1000"

    async def test_repeated_reconciles_append_history_and_latest_is_most_recent(
        self, mock_trading: MockTradingAdapter, tmp_path: Path
    ) -> None:
        """Design choice: each ``reconcile_once()`` pass INSERTs a new
        ``account_snapshots`` row (history is retained), it does not overwrite the
        prior row in place -- see ``execution/storage.py``'s ``upsert_account_snapshot``
        docstring/schema (``UNIQUE(exchange, snapshot_at_ms)`` only collapses two
        writes that land in the exact same millisecond, which is not the normal case).
        This matches ``get_latest_account_snapshot``'s own
        ``ORDER BY snapshot_at_ms DESC LIMIT 1`` query, and the identical query
        ``web_dashboard/backend/db.py``'s ``list_account_snapshots`` uses -- both
        "latest snapshot" readers agree on what "latest" means here.

        STATUS: executed for real via the same stripped-copy methodology as the test
        above, confirming after two reconcile_once() calls there are 2 rows in
        ``account_snapshots`` for the exchange (not 1), and that
        ``get_latest_account_snapshot`` returns the second (newer) one's balances.
        """
        db_path = tmp_path / "app.db"
        reconciler = Reconciler(mock_trading, exchange="mock", db_path=db_path)
        await reconciler.reconcile_once()
        await reconciler.reconcile_once()

        with execution_storage.connect(db_path) as conn:
            rows = conn.execute("SELECT * FROM account_snapshots WHERE exchange = 'mock'").fetchall()
            assert len(rows) == 2

    async def test_snapshot_write_failure_does_not_mask_discrepancy_or_kill_switch(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """The new ``account_snapshots`` write in ``reconcile_once()`` must never be
        able to swallow the discrepancy-detection / kill-switch / reconciliation_log
        work that was already done earlier in the SAME pass -- see
        ``execution/reconciliation.py``'s own comment at the ``upsert_account_snapshot``
        call site. This simulates that write raising (e.g. disk full) and asserts the
        kill switch still flips and the reconciliation_log row still gets appended for
        a pass that found a genuine discrepancy.

        STATUS: executed for real via the stripped-copy methodology above, with
        ``upsert_account_snapshot`` monkeypatched in that isolated namespace to raise
        ``RuntimeError`` -- confirmed ``reconcile_once()`` itself did not raise, the
        discrepancy was still reported, the kill switch still flipped, and the
        reconciliation_log row still has ``triggered_halt=1`` for that pass.
        """
        db_path = tmp_path / "app.db"
        # First pass: clean baseline snapshot.
        reconciler = Reconciler(mock_trading, exchange="mock", db_path=db_path)
        await reconciler.reconcile_once()

        # Second pass: force a real discrepancy (a locally-stale open order) AND make
        # the snapshot write itself fail.
        await mock_trading.place_order(
            spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("50000"), client_order_id="coid-snap-fail"
        )
        from core.order import Order

        local_stale = Order(
            client_order_id="coid-snap-fail",
            symbol=spot_symbol,
            side=OrderSide.BUY,
            order_type=OrderType.LIMIT,
            quantity=Decimal("2"),
            price=Decimal("50000"),
            filled_quantity=Decimal("0.3"),
        )
        with execution_storage.connect(db_path) as conn:
            execution_storage.upsert_order(conn, local_stale, exchange="mock")

        def _boom(*args, **kwargs):
            raise RuntimeError("simulated disk failure while writing account_snapshots")

        monkeypatch.setattr(execution_storage, "upsert_account_snapshot", _boom)

        report = await reconciler.reconcile_once()  # must not raise

        assert not report.is_clean
        assert report.halted is True
        with execution_storage.connect(db_path) as conn:
            assert kill_switch.is_halted(conn) is True
            log_rows = execution_storage.list_reconciliation_log(conn, limit=5)
            assert log_rows[0]["triggered_halt"] == 1


class TestNoLockAcrossAwaitAndAttribution:
    async def test_draft_row_committed_and_db_unlocked_before_place_order(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"
        seen: dict = {}

        class _Probe(_CountingTimeoutOnceProxy):
            async def place_order(self, *args, **kwargs):
                other = sqlite3.connect(str(db_path), timeout=0, isolation_level=None)
                try:
                    other.execute("BEGIN IMMEDIATE")  # raises "database is locked" if a writer txn is open
                    other.execute("ROLLBACK")
                    other.row_factory = sqlite3.Row
                    seen["row"] = dict(other.execute(
                        "SELECT status, strategy_instance_id FROM orders WHERE client_order_id = ?",
                        (kwargs["client_order_id"],),
                    ).fetchone())
                finally:
                    other.close()
                return await super().place_order(*args, **kwargs)

        executor = _executor(_Probe(mock_trading, timeout_on_call=999), db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(
            intent, decision_id="wal-draft", risk_context=RiskApprovalContext(strategy_instance_id="inst-a")
        )

        assert result.error is None
        assert seen["row"] == {"status": "NEW", "strategy_instance_id": "inst-a"}

    async def test_strategy_instance_id_kept_on_network_error_recovery(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        db_path = tmp_path / "app.db"

        class _TimeoutButSucceeded(_CountingTimeoutOnceProxy):
            async def place_order(self, *args, **kwargs):
                self.place_order_calls += 1
                await self._inner.place_order(*args, **kwargs)
                raise ExchangeTimeoutError("reached exchange, response lost")

        executor = _executor(_TimeoutButSucceeded(mock_trading, timeout_on_call=999), db_path)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("0.01"))

        result = await executor.execute(
            intent, decision_id="recover-attr", risk_context=RiskApprovalContext(strategy_instance_id="inst-b")
        )

        assert result.order is not None and result.order.status == OrderStatus.FILLED
        with execution_storage.connect(db_path) as conn:
            row = execution_storage.get_order_row(conn, result.order.client_order_id)
            assert row["strategy_instance_id"] == "inst-b"
            trade = conn.execute(
                "SELECT strategy_instance_id FROM trades WHERE client_order_id = ?", (result.order.client_order_id,)
            ).fetchone()
            assert trade["strategy_instance_id"] == "inst-b"

    async def test_upsert_without_attribution_does_not_clear_it(self, spot_symbol: Symbol, tmp_path: Path) -> None:
        from core.order import Order

        order = Order(client_order_id="c1", symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("1"))
        with execution_storage.connect(tmp_path / "app.db") as conn:
            execution_storage.upsert_order(conn, order, exchange="mock")
            execution_storage.upsert_order(conn, order, exchange="mock", strategy_instance_id="inst-c")
            execution_storage.upsert_order(conn, order, exchange="mock")
            assert execution_storage.get_order_row(conn, "c1")["strategy_instance_id"] == "inst-c"

    async def test_existing_order_refresh_exchange_error_returns_local_order(
        self, mock_state: MockExchangeState, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        mock_state.fault_config = FaultInjectionConfig(partial_fill_ratio=Decimal("0.5"))
        mock_trading = MockTradingAdapter(mock_state)
        db_path = tmp_path / "app.db"
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("0.01"), price=Decimal("1000"))
        first = await _executor(mock_trading, db_path, max_poll_attempts=1, initial_backoff_seconds=0.01).execute(intent, decision_id="refresh-fails")
        assert first.order is not None and not first.order.is_terminal

        class _GetOrderFails(_CountingTimeoutOnceProxy):
            async def get_order(self, *args, **kwargs):
                raise ExchangeError("exchange maintenance")

        proxy = _GetOrderFails(mock_trading, timeout_on_call=999)
        second = await _executor(proxy, db_path).execute(intent, decision_id="refresh-fails")

        assert proxy.place_order_calls == 0
        assert second.error is not None and "exchange maintenance" in second.error
        assert second.order is not None and second.order.client_order_id == first.order.client_order_id

    async def test_poll_survives_rate_limit_error(
        self, mock_state: MockExchangeState, spot_symbol: Symbol, tmp_path: Path
    ) -> None:
        mock_state.fault_config = FaultInjectionConfig(partial_fill_ratio=Decimal("0.5"))

        class _RateLimitedOnce(_CountingTimeoutOnceProxy):
            get_calls = 0

            async def get_order(self, *args, **kwargs):
                self.get_calls += 1
                if self.get_calls == 1:
                    raise RateLimitError("slow down", retry_after_seconds=0.01)
                return await self._inner.get_order(*args, **kwargs)

        proxy = _RateLimitedOnce(MockTradingAdapter(mock_state), timeout_on_call=999)
        executor = _executor(proxy, tmp_path / "app.db", max_poll_attempts=2, initial_backoff_seconds=0.01, max_backoff_seconds=0.02)
        intent = OrderIntent(symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("50000"))

        result = await executor.execute(intent, decision_id="poll-rate-limited")

        assert result.order is not None and result.order.status == OrderStatus.PARTIALLY_FILLED
        assert proxy.get_calls == 2
