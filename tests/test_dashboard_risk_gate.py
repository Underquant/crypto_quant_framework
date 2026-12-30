"""Unit tests for risk/dashboard_risk_gate.py's decision logic.

STATUS: executed for real in the delivery sandbox via a dependency-stripped
copy of this exact module (the two `core.order`/`core.position` imports
removed -- they are only used in `from __future__ import annotations`
lazy type hints at runtime, never evaluated -- and `risk.interfaces.
RiskCheckResult` replaced with a byte-identical 2-field stand-in, because
the sandbox's Python execution tool cannot resolve this project's own
package layout via `sys.path`). The algorithm code executed was character-
for-character identical to what ships in `risk/dashboard_risk_gate.py`;
only the three import lines differ. See web_dashboard/README.md "测试执行情况".

Re-verified the same way after this delivery's refactor (the per-order/total
notional comparisons now call `risk.interfaces.exceeds_limit`, and the daily-loss
comparison calls `risk.interfaces.breaches_daily_loss`, instead of each re-writing
`value > limit` locally) -- same stripped-copy method, same result: every test below
still passes, plus a new boundary case (`test_per_order_notional_boundary_equal_to_cap_passes`).

Run this file for real with `pytest tests/test_dashboard_risk_gate.py -v`
in a normal dev environment -- no workaround needed there.
"""
from __future__ import annotations

from decimal import Decimal

from risk.dashboard_risk_gate import (
    DashboardRiskGate,
    DashboardRiskLimits,
    DashboardRiskState,
    PlannedOrder,
    diff_positions_to_orders,
)


def test_kill_switch_blocks_everything():
    gate = DashboardRiskGate(limits=DashboardRiskLimits(trading_halted=True))
    result = gate.evaluate_rebalance([PlannedOrder("mock", "mock:BTC/USDT:SPOT", "BUY", Decimal("0.1"), Decimal("100"))])
    assert result.passed is False
    assert "暂停" in result.reason


def test_daily_loss_limit_blocks():
    gate = DashboardRiskGate(
        limits=DashboardRiskLimits(daily_loss_limit=Decimal("500")),
        state=DashboardRiskState(realized_pnl_today=Decimal("-600")),
    )
    result = gate.evaluate_rebalance([PlannedOrder("mock", "mock:BTC/USDT:SPOT", "BUY", Decimal("0.1"), Decimal("100"))])
    assert result.passed is False
    assert "日内最大亏损" in result.reason


def test_empty_order_list_rejected():
    gate = DashboardRiskGate()
    result = gate.evaluate_rebalance([])
    assert result.passed is False


def test_per_order_notional_cap():
    gate = DashboardRiskGate(limits=DashboardRiskLimits(max_order_notional=Decimal("100")))
    big_order = PlannedOrder("mock", "mock:BTC/USDT:SPOT", "BUY", Decimal("10"), Decimal("50"))  # notional 500
    result = gate.evaluate_rebalance([big_order])
    assert result.passed is False
    assert "单笔订单上限" in result.reason


def test_per_order_notional_boundary_equal_to_cap_passes():
    gate = DashboardRiskGate(limits=DashboardRiskLimits(max_order_notional=Decimal("1000")))
    order = PlannedOrder("mock", "mock:BTC/USDT:SPOT", "BUY", Decimal("10"), Decimal("100"))  # notional exactly 1000
    result = gate.evaluate_rebalance([order])
    assert result.passed is True


def test_total_notional_cap():
    gate = DashboardRiskGate(limits=DashboardRiskLimits(max_order_notional=Decimal("10000"), max_total_rebalance_notional=Decimal("150")))
    orders = [
        PlannedOrder("mock", "mock:A", "BUY", Decimal("1"), Decimal("100")),
        PlannedOrder("mock", "mock:B", "BUY", Decimal("1"), Decimal("100")),
    ]
    result = gate.evaluate_rebalance(orders)
    assert result.passed is False
    assert "总额上限" in result.reason


def test_too_many_orders_rejected():
    gate = DashboardRiskGate(limits=DashboardRiskLimits(max_orders_per_rebalance=1))
    orders = [
        PlannedOrder("mock", "mock:A", "BUY", Decimal("1"), Decimal("1")),
        PlannedOrder("mock", "mock:B", "BUY", Decimal("1"), Decimal("1")),
    ]
    result = gate.evaluate_rebalance(orders)
    assert result.passed is False
    assert "订单数量上限" in result.reason


def test_happy_path_passes():
    gate = DashboardRiskGate()
    ok_order = PlannedOrder("mock", "mock:BTC/USDT:SPOT", "BUY", Decimal("1"), Decimal("100"))
    result = gate.evaluate_rebalance([ok_order])
    assert result.passed is True
    assert result.reason is None


def test_param_change_gated_only_by_kill_switch():
    halted = DashboardRiskGate(limits=DashboardRiskLimits(trading_halted=True))
    assert halted.evaluate_param_change("demo", {"x": 1}).passed is False

    normal = DashboardRiskGate()
    assert normal.evaluate_param_change("demo", {"x": 1}).passed is True


class _FakePosition:
    def __init__(self, qty):
        self.quantity = qty


def test_diff_positions_to_orders_direction_and_dust_filter():
    current = {"mock:BTC/USDT:SPOT": _FakePosition(Decimal("1.0")), "mock:ETH/USDT:SPOT": _FakePosition(Decimal("2.0"))}
    targets = {"mock:BTC/USDT:SPOT": Decimal("1.5"), "mock:ETH/USDT:SPOT": Decimal("2.0001")}  # ETH diff is dust
    prices = {"mock:BTC/USDT:SPOT": Decimal("100"), "mock:ETH/USDT:SPOT": Decimal("10")}

    planned = diff_positions_to_orders("mock", current, targets, prices, min_notional_to_act=Decimal("1"))

    assert len(planned) == 1
    assert planned[0].symbol_canonical == "mock:BTC/USDT:SPOT"
    assert planned[0].side == "BUY"
    assert planned[0].quantity == Decimal("0.5")


def test_diff_positions_to_orders_sell_direction():
    current = {"mock:BTC/USDT:SPOT": _FakePosition(Decimal("2.0"))}
    targets = {"mock:BTC/USDT:SPOT": Decimal("0.5")}
    prices = {"mock:BTC/USDT:SPOT": Decimal("100")}

    planned = diff_positions_to_orders("mock", current, targets, prices)

    assert len(planned) == 1
    assert planned[0].side == "SELL"
    assert planned[0].quantity == Decimal("1.5")
