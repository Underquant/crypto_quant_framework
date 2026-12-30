"""ReconciliationService: mock adapter + temp SQLite. Asyncio is driven with
asyncio.run() so no pytest-asyncio plugin is needed."""
from __future__ import annotations

import asyncio
from decimal import Decimal

from core.contract import ContractSpec
from core.order import OrderSide, OrderType
from core.position import Position, PositionSide
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import ExchangeTimeoutError
from exchange_interface.mock_adapter.mock_state import MockExchangeState
from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter
from execution import kill_switch
from execution import storage as execution_storage
from execution.reconciliation_service import ReconciliationService
from notifications.base import EventType
from notifications.config import reset_dispatcher, set_dispatcher
from notifications.dispatcher import NotificationDispatcher

SYM = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock",
             native_symbol="BTCUSDT")


class _Recorder:
    def __init__(self):
        self.calls = []

    def notify(self, **kw):
        self.calls.append(kw)


class _Clock:
    def __init__(self):
        self.t = 1000.0

    def __call__(self):
        return self.t


def _setup(tmp_path, exchange_qty: Decimal):
    set_dispatcher(NotificationDispatcher(enabled=False))  # silence kill_switch's own global alert
    state = MockExchangeState()
    precision = PrecisionSpec(price=PrecisionRule(step=Decimal("0.01")),
                              quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")))
    state.register_contract(ContractSpec(symbol=SYM, precision=precision, is_active=True))
    trading = MockTradingAdapter(state)
    db = tmp_path / "exec.sqlite"
    order = asyncio.run(trading.place_order(SYM, OrderSide.BUY, OrderType.LIMIT, Decimal("0.5"), price=Decimal("100")))
    with execution_storage.connect(db) as conn:
        execution_storage.upsert_order(conn, order, exchange="mock")
    state.set_position(Position(symbol=SYM, side=PositionSide.LONG, quantity=exchange_qty,
                                entry_price=Decimal("100"), updated_at=Timestamp.now()))
    rec, clock = _Recorder(), _Clock()
    svc = ReconciliationService(trading, exchange="mock", db_path=db, dispatcher=rec, clock=clock)
    return state, svc, rec, clock, db


def _halted(db) -> bool:
    with execution_storage.connect(db) as conn:
        return kill_switch.is_halted(conn)


def test_match_no_alert(tmp_path):
    try:
        _, svc, rec, _, db = _setup(tmp_path, Decimal("0.5"))
        report = asyncio.run(svc.run_once())
        assert report is not None and report.is_clean
        assert rec.calls == [] and not _halted(db)
    finally:
        reset_dispatcher()


def test_mismatch_halts_and_alerts_once_then_debounces(tmp_path):
    try:
        _, svc, rec, clock, db = _setup(tmp_path, Decimal("0.7"))
        report = asyncio.run(svc.run_once())
        assert report.halted and _halted(db)
        assert len(rec.calls) == 1
        alert = rec.calls[0]
        assert alert["event_type"] == EventType.RECONCILIATION_DISCREPANCY
        assert SYM.canonical in alert["message"] and "0.5" in alert["message"] and "0.7" in alert["message"]
        assert "0.2" in alert["message"] and "对账" in alert["title"]

        clock.t += 300  # within 10 min: identical alert suppressed
        asyncio.run(svc.run_once())
        assert len(rec.calls) == 1
        clock.t += 301  # beyond 10 min: re-sent
        asyncio.run(svc.run_once())
        assert len(rec.calls) == 2
    finally:
        reset_dispatcher()


def test_within_tolerance_and_auto_halt_off(tmp_path):
    try:
        _, svc, rec, _, db = _setup(tmp_path, Decimal("0.5004"))
        svc.reconciler._position_rel_tolerance = Decimal("0.001")
        assert asyncio.run(svc.run_once()).is_clean
        svc.reconciler._position_rel_tolerance = Decimal("0")
        svc.reconciler._auto_halt = False
        report = asyncio.run(svc.run_once())
        assert not report.is_clean and not report.halted and not _halted(db)
        assert len(rec.calls) == 1
    finally:
        reset_dispatcher()


def test_exchange_errors_alert_after_threshold(tmp_path):
    try:
        _, svc, rec, _, _ = _setup(tmp_path, Decimal("0.5"))
        trading = svc.reconciler._trading
        real_get_balances = trading.get_balances

        async def unreachable():
            raise ExchangeTimeoutError("mock exchange unreachable")

        trading.get_balances = unreachable
        for _ in range(2):
            assert asyncio.run(svc.run_once()) is None
        assert rec.calls == []
        assert asyncio.run(svc.run_once()) is None
        assert len(rec.calls) == 1 and rec.calls[0]["event_type"] == EventType.RECONCILIATION_FAILURE
        asyncio.run(svc.run_once())  # debounced
        assert len(rec.calls) == 1
        trading.get_balances = real_get_balances
        assert asyncio.run(svc.run_once()) is not None and svc.consecutive_failures == 0
    finally:
        reset_dispatcher()


def test_run_loop_stops(tmp_path):
    try:
        _, svc, _, _, _ = _setup(tmp_path, Decimal("0.5"))
        svc.interval_seconds = 0.01

        async def go():
            task = asyncio.create_task(svc.run())
            await asyncio.sleep(0.05)
            svc.stop()
            await asyncio.wait_for(task, 1)

        asyncio.run(go())
    finally:
        reset_dispatcher()
