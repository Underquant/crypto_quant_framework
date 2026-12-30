"""Shared control/status state for the automatic trading runner (``execution/auto_trader.py``).

Lives in the same SQLite file as everything else (``config`` table + one
``auto_trader_cycles`` table) so the dashboard (``web_dashboard``) and the runner (a
separate process) talk only through the database -- no imports between them, same
pattern as ``execution/kill_switch.py``.

Config keys:

* ``auto_trader_control``   -- ``{"mode": AUTO|APPROVAL|PAUSED, "reason", "updated_by", "updated_at_ms"}``
* ``auto_trader_status``    -- last cycle summary + heartbeat + consecutive error count
* ``auto_trader_pending_plan`` -- the plan awaiting human approval (APPROVAL mode)
* ``auto_trader_flatten``   -- a confirmed "flatten all" request for the runner to execute
* ``auto_trader_account:<exchange>:<market>`` -- paper account equity/PnL summary
"""
from __future__ import annotations

import json
import sqlite3
import time

from execution import storage as execution_storage

MODE_AUTO = "AUTO"
MODE_APPROVAL = "APPROVAL"
MODE_PAUSED = "PAUSED"
MODES = (MODE_AUTO, MODE_APPROVAL, MODE_PAUSED)

PLAN_PENDING = "PENDING"
PLAN_APPROVED = "APPROVED"
PLAN_REJECTED = "REJECTED"
PLAN_EXPIRED = "EXPIRED"
PLAN_EXECUTED = "EXECUTED"
PLAN_SUPERSEDED = "SUPERSEDED"

FLATTEN_REQUESTED = "REQUESTED"
FLATTEN_DONE = "DONE"
FLATTEN_FAILED = "FAILED"

CONTROL_KEY = "auto_trader_control"
STATUS_KEY = "auto_trader_status"
PLAN_KEY = "auto_trader_pending_plan"
FLATTEN_KEY = "auto_trader_flatten"

_CYCLES_SCHEMA = """
CREATE TABLE IF NOT EXISTS auto_trader_cycles (
    cycle_id TEXT PRIMARY KEY,
    exchange TEXT NOT NULL,
    market TEXT NOT NULL,
    mode TEXT NOT NULL,
    status TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    plan_json TEXT,
    summary_json TEXT
);
CREATE INDEX IF NOT EXISTS ix_auto_trader_cycles_started ON auto_trader_cycles(started_at_ms);
"""


def now_ms() -> int:
    return int(time.time() * 1000)


def account_key(exchange: str, market: str) -> str:
    return f"auto_trader_account:{exchange}:{market}"


# -- mode ----------------------------------------------------------------------


def get_control(conn: sqlite3.Connection, *, default_mode: str = MODE_AUTO) -> dict:
    saved = execution_storage.get_config(conn, CONTROL_KEY)
    if not saved or saved.get("mode") not in MODES:
        return {"mode": default_mode, "reason": None, "updated_by": None, "updated_at_ms": None}
    return saved


def set_mode(conn: sqlite3.Connection, mode: str, *, actor: str, reason: str | None = None) -> dict:
    mode = mode.strip().upper()
    if mode not in MODES:
        raise ValueError(f"unknown mode {mode!r}; expected one of {MODES}")
    value = {"mode": mode, "reason": reason, "updated_by": actor, "updated_at_ms": now_ms()}
    execution_storage.set_config(conn, CONTROL_KEY, value)
    return value


# -- status --------------------------------------------------------------------


def get_status(conn: sqlite3.Connection) -> dict:
    return execution_storage.get_config(conn, STATUS_KEY) or {}


def update_status(conn: sqlite3.Connection, **fields) -> dict:
    status = get_status(conn)
    status.update(fields)
    execution_storage.set_config(conn, STATUS_KEY, status)
    return status


# -- pending plan (APPROVAL mode) ----------------------------------------------


def get_plan(conn: sqlite3.Connection) -> dict | None:
    return execution_storage.get_config(conn, PLAN_KEY)


def save_plan(conn: sqlite3.Connection, plan: dict) -> None:
    execution_storage.set_config(conn, PLAN_KEY, plan)


def expire_plan_if_needed(conn: sqlite3.Connection, *, at_ms: int | None = None) -> dict | None:
    plan = get_plan(conn)
    at_ms = at_ms if at_ms is not None else now_ms()
    if plan and plan.get("status") in (PLAN_PENDING, PLAN_APPROVED) and at_ms > int(plan["expires_at_ms"]):
        plan["status"] = PLAN_EXPIRED
        plan["decided_at_ms"] = at_ms
        save_plan(conn, plan)
    return plan


def decide_plan(conn: sqlite3.Connection, plan_id: str, *, approve: bool, actor: str, reason: str | None = None) -> tuple[bool, str | None, dict | None]:
    """Atomically move a PENDING, unexpired plan to APPROVED/REJECTED.

    Returns ``(ok, error, plan)``. Serialized with ``BEGIN IMMEDIATE`` so two
    concurrent decisions cannot both succeed.
    """
    if conn.in_transaction:
        conn.commit()
    conn.execute("BEGIN IMMEDIATE")
    try:
        plan = get_plan(conn)
        at = now_ms()
        if not plan or plan.get("plan_id") != plan_id:
            conn.rollback()
            return False, "计划不存在或已被新计划替代 / plan not found or superseded", plan
        if plan.get("status") != PLAN_PENDING:
            conn.rollback()
            return False, f"计划状态为 {plan.get('status')}，不能再审批 / plan is not pending", plan
        if at > int(plan["expires_at_ms"]):
            plan["status"] = PLAN_EXPIRED
            plan["decided_at_ms"] = at
            execution_storage.set_config(conn, PLAN_KEY, plan)  # commits
            return False, "计划已过期 / plan expired", plan
        plan["status"] = PLAN_APPROVED if approve else PLAN_REJECTED
        plan["decided_by"] = actor
        plan["decided_at_ms"] = at
        plan["decision_reason"] = reason
        execution_storage.set_config(conn, PLAN_KEY, plan)  # commits
        return True, None, plan
    except Exception:
        if conn.in_transaction:
            conn.rollback()
        raise


# -- flatten -------------------------------------------------------------------


def get_flatten(conn: sqlite3.Connection) -> dict | None:
    return execution_storage.get_config(conn, FLATTEN_KEY)


def request_flatten(conn: sqlite3.Connection, *, request_id: str, actor: str, exchange: str, market: str) -> dict:
    value = {
        "request_id": request_id, "status": FLATTEN_REQUESTED, "requested_by": actor,
        "requested_at_ms": now_ms(), "exchange": exchange, "market": market,
    }
    execution_storage.set_config(conn, FLATTEN_KEY, value)
    return value


def finish_flatten(conn: sqlite3.Connection, request_id: str, *, ok: bool, result: dict) -> None:
    current = get_flatten(conn)
    if not current or current.get("request_id") != request_id:
        return
    current.update(status=FLATTEN_DONE if ok else FLATTEN_FAILED, finished_at_ms=now_ms(), result=result)
    execution_storage.set_config(conn, FLATTEN_KEY, current)


# -- cycles table --------------------------------------------------------------


def ensure_schema(conn: sqlite3.Connection) -> None:
    conn.executescript(_CYCLES_SCHEMA)
    conn.commit()


def get_cycle(conn: sqlite3.Connection, cycle_id: str) -> dict | None:
    ensure_schema(conn)
    row = conn.execute("SELECT * FROM auto_trader_cycles WHERE cycle_id = ?", (cycle_id,)).fetchone()
    if row is None:
        return None
    out = dict(row)
    out["plan"] = json.loads(out.pop("plan_json")) if out.get("plan_json") else None
    out["summary"] = json.loads(out.pop("summary_json")) if out.get("summary_json") else None
    return out


def upsert_cycle(conn: sqlite3.Connection, *, cycle_id: str, exchange: str, market: str, mode: str, status: str,
                 started_at_ms: int, finished_at_ms: int | None = None, plan: list | None = None,
                 summary: dict | None = None) -> None:
    ensure_schema(conn)
    conn.execute(
        "INSERT INTO auto_trader_cycles(cycle_id, exchange, market, mode, status, started_at_ms, finished_at_ms, plan_json, summary_json) "
        "VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(cycle_id) DO UPDATE SET mode=excluded.mode, status=excluded.status, "
        "finished_at_ms=excluded.finished_at_ms, plan_json=COALESCE(excluded.plan_json, auto_trader_cycles.plan_json), "
        "summary_json=COALESCE(excluded.summary_json, auto_trader_cycles.summary_json)",
        (cycle_id, exchange, market, mode, status, started_at_ms, finished_at_ms,
         json.dumps(plan, default=str) if plan is not None else None,
         json.dumps(summary, default=str) if summary is not None else None),
    )
    conn.commit()


def list_cycles(conn: sqlite3.Connection, *, limit: int = 20) -> list[dict]:
    ensure_schema(conn)
    rows = conn.execute("SELECT * FROM auto_trader_cycles ORDER BY started_at_ms DESC LIMIT ?", (limit,)).fetchall()
    out = []
    for row in rows:
        d = dict(row)
        d.pop("plan_json", None)
        d["summary"] = json.loads(d.pop("summary_json")) if d.get("summary_json") else None
        out.append(d)
    return out
