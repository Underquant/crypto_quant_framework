"""Automatic trading runner (execution/auto_trader.py) against the paper adapter."""
from __future__ import annotations

from decimal import Decimal

import pytest

from execution import auto_trader_control as ctl
from execution import kill_switch
from execution import storage as execution_storage
from execution.auto_trader import AutoTrader, AutoTraderSettings, LiveTradingRefused, SingleInstanceLock, check_live_allowed
from execution.reconciliation import Reconciler
from exchange_interface.errors import NetworkError
from exchange_interface.paper_adapter import PaperConfig, PaperTradingAdapter, StaticPriceSource
from strategy.target_weight_strategy import TargetWeightStrategy

TS = 1_800_000_000.0


class _Recorder:
    def __init__(self):
        self.events = []

    def notify(self, **kwargs):
        self.events.append(kwargs)


def _strategy_loader(conn):
    return TargetWeightStrategy(
        target_weights={"paper:BTC/USDT:SPOT": Decimal("0.5"), "paper:ETH/USDT:SPOT": Decimal("0.3"), "mock:BTC/USDT:SPOT": Decimal("0.9")},
        rebalance_threshold_pct=Decimal("0.01"),
    )


@pytest.fixture
def env(tmp_path):
    source = StaticPriceSource({"BTCUSDT": 100, "ETHUSDT": 50})
    trading = PaperTradingAdapter(
        PaperConfig(state_path=tmp_path / "paper.json", initial_quote=Decimal("1000"), slippage_bps=Decimal("0"), taker_fee_rate=Decimal("0")),
        price_source=source,
    )
    settings = AutoTraderSettings(db_path=str(tmp_path / "app.db"), align_to_interval=False, interval_seconds=300,
                                  approval_ttl_seconds=600, max_consecutive_errors=3)
    recorder = _Recorder()
    trader = AutoTrader(trading, settings, strategy_loader=_strategy_loader, dispatcher=recorder, clock=lambda: TS)
    return trader, trading, source, recorder, settings


def _orders(settings):
    with execution_storage.connect(settings.db_path) as conn:
        return [dict(r) for r in conn.execute("SELECT * FROM orders ORDER BY id").fetchall()]


def _mode(settings):
    with execution_storage.connect(settings.db_path) as conn:
        return ctl.get_control(conn)["mode"]


async def test_auto_cycle_places_expected_orders(env):
    trader, trading, _, recorder, settings = env
    summary = await trader.run_cycle(ts=TS)
    assert summary["status"] == "COMPLETED", summary
    placed = {(o["symbol_canonical"], o["side"], o["quantity"]) for o in summary["orders"]}
    assert placed == {("paper:BTC/USDT:SPOT", "BUY", "5.00000"), ("paper:ETH/USDT:SPOT", "BUY", "6.00000")}
    assert {o["status"] for o in summary["orders"]} == {"FILLED"}
    positions = {p.symbol.canonical: p.quantity for p in await trading.get_positions()}
    assert positions == {"paper:BTC/USDT:SPOT": Decimal("5"), "paper:ETH/USDT:SPOT": Decimal("6")}
    assert len(_orders(settings)) == 2
    assert Decimal(summary["account"]["equity"]) == Decimal("1000")
    assert any(e["event_type"] == "auto_trader_cycle" for e in recorder.events)
    # Next cycle: already on target -> nothing to do.
    nxt = await trader.run_cycle(ts=TS + 300)
    assert nxt["status"] == "NO_ACTION" and len(_orders(settings)) == 2


async def test_rerun_of_same_cycle_is_idempotent(env):
    trader, trading, _, _, settings = env
    first = await trader.run_cycle(ts=TS)
    assert first["status"] == "COMPLETED"
    assert (await trader.run_cycle(ts=TS))["status"] == "SKIPPED"
    # Simulate a crash mid-cycle: the stored plan is replayed with the same decision ids.
    with execution_storage.connect(settings.db_path) as conn:
        conn.execute("UPDATE auto_trader_cycles SET status='RUNNING'")
        conn.commit()
    again = await trader.run_cycle(ts=TS)
    assert again["status"] == "COMPLETED"
    assert {o["client_order_id"] for o in again["orders"]} == {o["client_order_id"] for o in first["orders"]}
    assert len(_orders(settings)) == 2
    assert {p.symbol.canonical: p.quantity for p in await trading.get_positions()}["paper:BTC/USDT:SPOT"] == Decimal("5")


async def test_kill_switch_halts_cycle_and_remaining_orders(env):
    trader, _, _, _, settings = env
    with execution_storage.connect(settings.db_path) as conn:
        kill_switch.set_halted(conn, True, reason="test")
    summary = await trader.run_cycle(ts=TS)
    assert summary["status"] == "HALTED" and _orders(settings) == []
    with execution_storage.connect(settings.db_path) as conn:
        kill_switch.set_halted(conn, False, reason="test")
    plan = await trader.compute_plan()
    assert len(plan) == 2
    with execution_storage.connect(settings.db_path) as conn:
        kill_switch.set_halted(conn, True, reason="before order")
    results, errors = await trader.execute_plan(plan, decision_prefix="t")
    assert results == [] and "kill switch" in errors[0] and _orders(settings) == []


async def test_paused_mode_places_no_orders(env):
    trader, _, _, _, settings = env
    with execution_storage.connect(settings.db_path) as conn:
        ctl.set_mode(conn, ctl.MODE_PAUSED, actor="ops")
    summary = await trader.run_cycle(ts=TS)
    assert summary["status"] == "PAUSED" and _orders(settings) == []


async def test_approval_mode_executes_only_after_approve(env):
    trader, trading, _, _, settings = env
    with execution_storage.connect(settings.db_path) as conn:
        ctl.set_mode(conn, ctl.MODE_APPROVAL, actor="ops")
    summary = await trader.run_cycle(ts=TS)
    assert summary["status"] == "PLAN_CREATED" and _orders(settings) == []
    await trader.poll_control()
    assert _orders(settings) == []
    with execution_storage.connect(settings.db_path) as conn:
        plan = ctl.get_plan(conn)
        assert plan["status"] == ctl.PLAN_PENDING and len(plan["orders"]) == 2
        ok, err, _ = ctl.decide_plan(conn, plan["plan_id"], approve=True, actor="ops")
        assert ok, err
    await trader.poll_control()
    assert len(_orders(settings)) == 2
    with execution_storage.connect(settings.db_path) as conn:
        assert ctl.get_plan(conn)["status"] == ctl.PLAN_EXECUTED
        assert ctl.get_cycle(conn, plan["cycle_id"])["status"] == "COMPLETED"
    await trader.poll_control()  # executed plan is not executed twice
    assert len(_orders(settings)) == 2


async def test_approval_plan_rejected_or_expired_never_executes(env):
    trader, _, _, _, settings = env
    with execution_storage.connect(settings.db_path) as conn:
        ctl.set_mode(conn, ctl.MODE_APPROVAL, actor="ops")
    await trader.run_cycle(ts=TS)
    with execution_storage.connect(settings.db_path) as conn:
        plan = ctl.get_plan(conn)
        assert ctl.decide_plan(conn, plan["plan_id"], approve=False, actor="ops")[0]
        assert not ctl.decide_plan(conn, plan["plan_id"], approve=True, actor="ops")[0]
    await trader.poll_control()
    assert _orders(settings) == []
    trader.settings.approval_ttl_seconds = -1
    await trader.run_cycle(ts=TS + 300)
    with execution_storage.connect(settings.db_path) as conn:
        plan = ctl.get_plan(conn)
        ok, err, plan = ctl.decide_plan(conn, plan["plan_id"], approve=True, actor="ops")
        assert not ok and plan["status"] == ctl.PLAN_EXPIRED
    await trader.poll_control()
    assert _orders(settings) == []


async def test_consecutive_errors_auto_pause(env):
    trader, _, source, recorder, settings = env
    source.error = NetworkError("price feed down")
    for i in range(3):
        assert (await trader.run_cycle(ts=TS + 300 * i))["status"] == "ERROR"
    assert _mode(settings) == ctl.MODE_PAUSED
    assert any(e["event_type"] == "auto_trader_paused" for e in recorder.events)
    source.error = None
    assert (await trader.run_cycle(ts=TS + 900))["status"] == "PAUSED"
    assert _orders(settings) == []


async def test_flatten_all_closes_positions(env):
    trader, trading, _, _, settings = env
    await trader.run_cycle(ts=TS)
    with execution_storage.connect(settings.db_path) as conn:
        ctl.set_mode(conn, ctl.MODE_PAUSED, actor="ops")
        ctl.request_flatten(conn, request_id="f1", actor="ops", exchange="paper", market="spot")
    await trader.poll_control()
    assert await trading.get_positions() == []
    with execution_storage.connect(settings.db_path) as conn:
        assert ctl.get_flatten(conn)["status"] == ctl.FLATTEN_DONE


async def test_reconciliation_stays_clean_while_auto_trading(env):
    trader, trading, source, _, settings = env
    recon = Reconciler(trading, exchange="paper", db_path=settings.db_path, compare_local_positions=True)
    assert (await recon.reconcile_once()).is_clean
    await trader.run_cycle(ts=TS)
    assert (await recon.reconcile_once()).is_clean
    source.set_price("BTCUSDT", 140)
    await trader.run_cycle(ts=TS + 300)
    report = await recon.reconcile_once()
    assert report.is_clean, report.discrepancies
    with execution_storage.connect(settings.db_path) as conn:
        assert not kill_switch.is_halted(conn)


def test_live_exchange_refused_without_explicit_opt_in():
    check_live_allowed("paper", False)
    with pytest.raises(LiveTradingRefused):
        check_live_allowed("binance", False)
    check_live_allowed("binance", True)
    assert AutoTraderSettings().exchange == "paper"


def test_single_instance_lock(tmp_path):
    first = SingleInstanceLock(tmp_path / "runner.lock")
    second = SingleInstanceLock(tmp_path / "runner.lock")
    assert first.acquire()
    try:
        assert not second.acquire()
    finally:
        first.release()
    assert second.acquire()
    second.release()
