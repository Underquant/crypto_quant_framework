"""Tests for execution.risk_gate's composition (CompositeRiskApprover) and the
shared kill switch (GeneralRiskGateApprover / DashboardRiskGateApprover both reading
execution.kill_switch's single flag).

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same sandbox limitation documented in execution/README.md and repeated in every test
file added after it (including this project's own tests/test_execution_order_executor
.py): this sandbox's Python tool cannot resolve this project's own multi-package
layout (``core``, ``execution``, ``risk``, ``exchange_interface`` as import-time
siblings) via ``sys.path``/``importlib``. Unlike ``risk/general_risk_gate.py``'s pure
logic (verified for real via a dependency-stripped standalone copy -- see
``tests/test_general_risk_gate.py``'s own docstring), this file exercises
``execution.risk_gate`` wired to a REAL sqlite3 file and three other project modules
(``execution.kill_switch``, ``execution.storage``, ``risk.dashboard_risk_gate``) at
once; stripping and re-assembling that whole graph into one standalone script was
judged not worth the duplication risk it would introduce (a hand-rewritten
``execution/storage.py`` schema drifting from the real one would be worse than no
standalone run at all). These tests were therefore written to this project's existing
conventions (``tests/conftest.py`` fixtures, real ``sqlite3`` files, no mocking of
``execution.storage``) and checked with ``ast.parse()`` plus a careful manual
trace-through against ``execution/risk_gate.py``'s and ``execution/kill_switch.py``'s
actual code -- but NOT executed here. Run `pytest tests/test_execution_risk_gate.py -v`
in a normal dev environment with this project's dependencies installed to confirm.
"""
from __future__ import annotations

from decimal import Decimal
from pathlib import Path

import pytest

from core.order import Order, OrderSide, OrderType
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from execution import kill_switch, storage as execution_storage
from execution.risk_gate import (
    AlwaysApprove,
    CompositeRiskApprover,
    DashboardRiskGateApprover,
    GeneralRiskGateApprover,
    RiskApprovalContext,
    default_combined_approver,
)
from risk.interfaces import RiskCheckResult

SYMBOL = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")


def _order(qty="1", price="100") -> Order:
    return Order(
        client_order_id="c1",
        symbol=SYMBOL,
        side=OrderSide.BUY,
        order_type=OrderType.LIMIT,
        quantity=Decimal(qty),
        price=Decimal(price),
    )


class _AlwaysReject:
    def approve(self, conn, order, *, reference_price=None, context=None):
        return RiskCheckResult(passed=False, reason="forced rejection for test")


class TestCompositeRiskApprover:
    def test_first_rejection_wins_and_short_circuits(self, tmp_path: Path):
        db_path = tmp_path / "app.db"
        calls = []

        class _TrackingApprove:
            def approve(self, conn, order, *, reference_price=None, context=None):
                calls.append("second")
                return RiskCheckResult(passed=True, reason=None)

        composite = CompositeRiskApprover([_AlwaysReject(), _TrackingApprove()])
        with execution_storage.connect(db_path) as conn:
            result = composite.approve(conn, _order())
        assert result.passed is False
        assert result.reason == "forced rejection for test"
        assert calls == []  # the second approver must never run once the first rejects

    def test_all_pass_when_every_approver_passes(self, tmp_path: Path):
        db_path = tmp_path / "app.db"
        composite = CompositeRiskApprover([AlwaysApprove(), AlwaysApprove()])
        with execution_storage.connect(db_path) as conn:
            result = composite.approve(conn, _order())
        assert result.passed is True


class TestSharedKillSwitch:
    """Confirms GeneralRiskGateApprover and DashboardRiskGateApprover genuinely read
    the SAME shared flag -- flipping it through execution.kill_switch is visible to
    both, immediately, with no separate "general" halt state to drift out of sync."""

    def test_kill_switch_blocks_general_approver(self, tmp_path: Path):
        db_path = tmp_path / "app.db"
        approver = GeneralRiskGateApprover(exchange="mock")
        with execution_storage.connect(db_path) as conn:
            before = approver.approve(
                conn,
                _order(),
                reference_price=Decimal("100"),
                context=RiskApprovalContext(market_data_timestamp=Timestamp.now()),
            )
            assert before.passed is True

            kill_switch.set_halted(conn, True, reason="test halt")

            after = approver.approve(
                conn,
                _order(),
                reference_price=Decimal("100"),
                context=RiskApprovalContext(market_data_timestamp=Timestamp.now()),
            )
            assert after.passed is False
            assert "暂停" in after.reason

    def test_kill_switch_blocks_dashboard_approver_too(self, tmp_path: Path):
        db_path = tmp_path / "app.db"
        dashboard_approver = DashboardRiskGateApprover(exchange="mock")
        with execution_storage.connect(db_path) as conn:
            kill_switch.set_halted(conn, True, reason="test halt")
            result = dashboard_approver.approve(conn, _order(), reference_price=Decimal("100"))
        assert result.passed is False

    def test_default_combined_approver_blocked_by_either_check(self, tmp_path: Path):
        """default_combined_approver runs the general chain AND the dashboard's own
        checks -- halting via the shared kill switch must block it regardless of
        which sub-approver's kill-switch read happens to run first."""
        db_path = tmp_path / "app.db"
        combined = default_combined_approver("mock")
        with execution_storage.connect(db_path) as conn:
            kill_switch.set_halted(conn, True, reason="test halt")
            result = combined.approve(conn, _order(), reference_price=Decimal("100"))
        assert result.passed is False

    def test_not_halted_by_default(self, tmp_path: Path):
        db_path = tmp_path / "app.db"
        with execution_storage.connect(db_path) as conn:
            assert kill_switch.is_halted(conn) is False
