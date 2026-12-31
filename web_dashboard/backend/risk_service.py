"""Loads/saves the dashboard's risk gate configuration + state in SQLite.

Reuses the existing ``config`` key/value table (see
``storage/sqlite_models.ConfigRecord``) under two keys:

* ``dashboard_risk_limits`` -- the operator-editable thresholds
  (:class:`risk.dashboard_risk_gate.DashboardRiskLimits`). Not exposed
  through any dashboard write endpoint in this delivery (see
  web_dashboard/README.md "已知限制") -- edit it directly in SQLite or via
  a follow-up admin endpoint; the dashboard only *displays* it today.
* ``dashboard_risk_state`` -- the mutable observed state
  (:class:`risk.dashboard_risk_gate.DashboardRiskState`): today's realized/
  unrealized PnL and the last rejection, updated by
  ``rebalance_service``/``params_service`` whenever a risk check runs.
"""
from __future__ import annotations

import sqlite3
import time

from execution import kill_switch as execution_kill_switch
from risk.dashboard_risk_gate import (
    DashboardRiskGate,
    dashboard_risk_limits_from_config,
    dashboard_risk_state_from_config,
    dashboard_risk_state_to_config,
)
from web_dashboard.backend import db

_LIMITS_KEY = "dashboard_risk_limits"
_STATE_KEY = "dashboard_risk_state"


def load_risk_gate(conn: sqlite3.Connection) -> DashboardRiskGate:
    """Load limits/state fresh from SQLite every call -- deliberately not cached, so a
    kill-switch flip made by anyone else writing the same config key (e.g.
    ``execution/kill_switch.py`` after a reconciliation discrepancy, see
    ``execution/README.md``) is visible on the very next call, not just after this
    process restarts.
    """
    limits = dashboard_risk_limits_from_config(db.get_config(conn, _LIMITS_KEY))
    state = dashboard_risk_state_from_config(db.get_config(conn, _STATE_KEY))
    return DashboardRiskGate(limits=limits, state=state)


def persist_risk_state(conn: sqlite3.Connection, gate: DashboardRiskGate) -> None:
    db.set_config(conn, _STATE_KEY, dashboard_risk_state_to_config(gate.state))


def record_rejection_and_persist(conn: sqlite3.Connection, gate: DashboardRiskGate, reason: str) -> None:
    gate.record_rejection(reason, at_ms=int(time.time() * 1000))
    persist_risk_state(conn, gate)


def set_trading_halted(conn: sqlite3.Connection, *, halted: bool, actor: str, reason: str | None = None) -> bool:
    """The dashboard's manual "stop trading" / "resume trading" action.

    Deliberately calls ``execution.kill_switch.set_halted`` -- the exact same shared
    convergence point ``execution.reconciliation.Reconciler`` and
    ``execution.order_executor.SqliteOrderExecutor`` already flip after a
    reconciliation discrepancy or an ambiguous order -- rather than writing the
    ``dashboard_risk_limits`` config key directly here. That keeps this module from
    duplicating kill-switch logic (including its notification side effect: flipping
    the switch this way fires the same "kill switch triggered/cleared" alert as every
    other trigger path, see ``execution/kill_switch.py``) and guarantees there is only
    ever one code path that can flip this flag.

    Returns the new halted state (always ``bool(halted)``) for the caller's response.
    """
    default_reason = "\u4eba\u5de5\u6682\u505c\u4ea4\u6613" if halted else "\u4eba\u5de5\u6062\u590d\u4ea4\u6613"
    full_reason = f"{reason or default_reason}\uff08\u64cd\u4f5c\u4eba={actor}\uff09"
    execution_kill_switch.set_halted(conn, halted, reason=full_reason)
    return bool(halted)
