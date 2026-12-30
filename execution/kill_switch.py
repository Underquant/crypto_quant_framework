"""The shared kill switch: a single global on/off flag for new order submissions.

Deliberately reuses the exact same SQLite ``config`` key (``"dashboard_risk_limits"``,
field ``trading_halted``) that ``risk.dashboard_risk_gate.DashboardRiskLimits.trading_halted``
/ ``web_dashboard/backend/risk_service.py`` already read and write -- not a parallel,
disconnected flag. Setting it from here (e.g. after ``execution.reconciliation.Reconciler``
finds a discrepancy) genuinely blocks:

* The dashboard's next ``rebalance_service.confirm_rebalance()`` call -- its risk gate
  (``risk_service.load_risk_gate``) reloads this same config key fresh on every call,
  see that module's own docstring.
* This module's own ``execution.order_executor.SqliteOrderExecutor.execute()`` -- via
  ``execution.risk_gate.DashboardRiskGateApprover``, which also reloads this same key
  fresh on every ``approve()`` call rather than caching a stale snapshot.

This module does not import ``web_dashboard`` -- execution must stay usable without a
web layer; the dependency only goes the other way (``web_dashboard`` -> ``execution``).
It talks to the shared ``config`` table directly, through ``execution/storage.py``, the
same way ``web_dashboard/backend/risk_service.py`` does independently -- both sides
read/write the identical JSON shape (via ``risk.dashboard_risk_gate``'s shared
(de)serialization helpers) so that either one changing the flag is visible to the other
without needing to import each other.
"""
from __future__ import annotations

import logging
import sqlite3

from execution import storage as execution_storage
from notifications.base import EventType, Severity
from notifications.config import get_dispatcher

logger = logging.getLogger(__name__)

_LIMITS_KEY = "dashboard_risk_limits"


def is_halted(conn: sqlite3.Connection) -> bool:
    saved = execution_storage.get_config(conn, _LIMITS_KEY)
    if not saved:
        return False
    return bool(saved.get("trading_halted", False))


def set_halted(conn: sqlite3.Connection, halted: bool, *, reason: str | None = None) -> None:
    """Flip the shared kill switch, preserving every other field already stored under
    this config key (e.g. the dashboard's own ``max_order_notional`` etc.) -- this is a
    read-merge-write, never a blind overwrite of the whole limits blob.

    This is the single convergence point for *every* way the kill switch can flip in
    this codebase -- risk-rejection-driven halts, ``execution.reconciliation.Reconciler``
    discrepancy halts, ``execution.order_executor.SqliteOrderExecutor``'s ambiguous-order
    halt, and the dashboard's manual "stop trading"/"resume trading" action
    (``web_dashboard/backend/risk_service.set_trading_halted``, used by the
    ``POST /api/dashboard/kill_switch`` route) -- every one of them calls this same
    function rather than writing the config key directly. Because every caller funnels
    through here, firing one notification from this one place -- rather than
    duplicating a call at every call site -- guarantees nobody can flip the switch
    silently.
    """
    saved = execution_storage.get_config(conn, _LIMITS_KEY) or {}
    previously_halted = bool(saved.get("trading_halted", False))
    saved["trading_halted"] = bool(halted)
    if reason is not None:
        saved["trading_halted_reason"] = reason
    execution_storage.set_config(conn, _LIMITS_KEY, saved)

    if bool(halted) != previously_halted:
        _notify_halt_change(bool(halted), reason)


def _notify_halt_change(halted: bool, reason: str | None) -> None:
    """Best-effort alert that the shared kill switch flipped. Wrapped in its own
    broad ``try/except`` as defense in depth on top of
    ``NotificationDispatcher.notify()``'s own guarantee that it never raises or blocks
    -- the kill switch itself, the single most safety-critical flag in this codebase,
    must never fail to persist just because sending an alert about it had a problem.
    """
    try:
        dispatcher = get_dispatcher()
        if halted:
            dispatcher.notify(
                event_type=EventType.KILL_SWITCH_TRIGGERED,
                title="\u4ea4\u6613\u5df2\u88ab Kill Switch \u6682\u505c",
                message=reason or "kill switch \u5df2\u542f\u7528\uff0c\u672a\u63d0\u4f9b\u5177\u4f53\u539f\u56e0\u3002",
                severity=Severity.CRITICAL,
            )
        else:
            dispatcher.notify(
                event_type=EventType.KILL_SWITCH_CLEARED,
                title="\u4ea4\u6613 Kill Switch \u5df2\u89e3\u9664",
                message=reason or "kill switch \u5df2\u88ab\u6e05\u9664\uff0c\u4ea4\u6613\u53ef\u6062\u590d\u3002",
                severity=Severity.INFO,
            )
    except Exception:  # noqa: BLE001 - must never affect the kill switch write above
        logger.exception("notification dispatch failed while flipping kill switch; kill switch state itself was already persisted")
