"""Dashboard side of the automatic trading runner (``execution/auto_trader.py``).

The dashboard never places orders for the auto trader itself: it only flips shared
state in SQLite (mode, plan approval, flatten request) that the runner process reads.
Approving a plan and "flatten all" reuse the dashboard's preview -> confirm token flow
(``security.issue_token``/``verify_token`` + single-use nonce), so a confirm can only
act on exactly what was previewed.
"""
from __future__ import annotations

import sqlite3
import uuid

from execution import auto_trader_control as ctl
from execution import kill_switch
from web_dashboard.backend import config, db
from web_dashboard.backend.security import TokenError, issue_token, verify_token

ACTION_APPROVE_PLAN = "auto_trader_approve_plan"
ACTION_FLATTEN = "auto_trader_flatten"


class AutoTraderRequestError(Exception):
    """A 4xx: bad mode, unknown/expired plan, bad token."""


def _audit(conn, *, request_id: str, actor: str, action: str, payload: dict, result: dict | None = None) -> None:
    db.append_audit_log(conn, request_id=request_id, actor=actor, action_type=action, step="execution",
                        request_payload=payload, execution_result=result)


def get_status(conn: sqlite3.Connection, *, exchange: str | None = None, market: str | None = None) -> dict:
    exchange = exchange or config.AUTO_EXCHANGE
    market = market or config.AUTO_MARKET
    ctl.expire_plan_if_needed(conn)
    return {
        "exchange": exchange,
        "market": market,
        "control": ctl.get_control(conn, default_mode=config.AUTO_DEFAULT_MODE),
        "trading_halted": kill_switch.is_halted(conn),
        "runner": ctl.get_status(conn),
        "pending_plan": ctl.get_plan(conn),
        "flatten": ctl.get_flatten(conn),
        "account": db.get_config(conn, ctl.account_key(exchange, market)),
        "recent_cycles": ctl.list_cycles(conn, limit=10),
    }


def set_mode(conn: sqlite3.Connection, *, mode: str, actor: str, reason: str | None) -> dict:
    try:
        value = ctl.set_mode(conn, mode, actor=actor, reason=reason)
    except ValueError as exc:
        raise AutoTraderRequestError(str(exc)) from exc
    _audit(conn, request_id=f"auto_mode-{uuid.uuid4()}", actor=actor, action="auto_trader_mode", payload={"mode": value["mode"], "reason": reason})
    return value


def _plan_payload(plan: dict) -> dict:
    return {"plan_id": plan["plan_id"], "orders": plan["orders"]}


def preview_plan_approval(conn: sqlite3.Connection, *, plan_id: str, actor: str) -> dict:
    plan = ctl.expire_plan_if_needed(conn)
    if not plan or plan.get("plan_id") != plan_id:
        raise AutoTraderRequestError("计划不存在或已被替代 / plan not found")
    if plan.get("status") != ctl.PLAN_PENDING:
        raise AutoTraderRequestError(f"计划状态为 {plan.get('status')}，无法审批")
    request_id = str(uuid.uuid4())
    remaining = max(1, (int(plan["expires_at_ms"]) - ctl.now_ms()) // 1000)
    issued = issue_token(config.TOKEN_SECRET, action=ACTION_APPROVE_PLAN, payload=_plan_payload(plan),
                         ttl_seconds=int(min(config.PREVIEW_TOKEN_TTL_SECONDS, remaining)), nonce=request_id)
    return {"request_id": request_id, "token": issued.token, "expires_at_ms": int(issued.expires_at * 1000), "plan": plan}


def approve_plan(conn: sqlite3.Connection, *, plan_id: str, token: str, actor: str) -> dict:
    plan = ctl.get_plan(conn)
    if not plan or plan.get("plan_id") != plan_id:
        raise AutoTraderRequestError("计划不存在或已被替代 / plan not found")
    try:
        nonce = verify_token(config.TOKEN_SECRET, token, action=ACTION_APPROVE_PLAN, payload=_plan_payload(plan))
        db.consume_token_nonce(conn, nonce)
    except (TokenError, db.TokenAlreadyConsumedError) as exc:
        raise AutoTraderRequestError(f"token 校验失败：{exc}") from exc
    ok, error, plan = ctl.decide_plan(conn, plan_id, approve=True, actor=actor)
    _audit(conn, request_id=nonce, actor=actor, action="auto_trader_plan_approve", payload={"plan_id": plan_id}, result={"ok": ok, "error": error})
    if not ok:
        raise AutoTraderRequestError(error or "审批失败")
    return {"accepted": True, "plan": plan}


def reject_plan(conn: sqlite3.Connection, *, plan_id: str, actor: str, reason: str | None) -> dict:
    ok, error, plan = ctl.decide_plan(conn, plan_id, approve=False, actor=actor, reason=reason)
    _audit(conn, request_id=f"auto_reject-{uuid.uuid4()}", actor=actor, action="auto_trader_plan_reject", payload={"plan_id": plan_id, "reason": reason}, result={"ok": ok, "error": error})
    if not ok:
        raise AutoTraderRequestError(error or "拒绝失败")
    return {"accepted": True, "plan": plan}


def _flatten_payload(exchange: str, market: str) -> dict:
    return {"exchange": exchange, "market": market}


def preview_flatten(conn: sqlite3.Connection, *, actor: str, exchange: str | None = None, market: str | None = None) -> dict:
    exchange = exchange or config.AUTO_EXCHANGE
    market = market or config.AUTO_MARKET
    request_id = str(uuid.uuid4())
    issued = issue_token(config.TOKEN_SECRET, action=ACTION_FLATTEN, payload=_flatten_payload(exchange, market),
                         ttl_seconds=config.PREVIEW_TOKEN_TTL_SECONDS, nonce=request_id)
    account = db.get_config(conn, ctl.account_key(exchange, market)) or {}
    return {
        "request_id": request_id,
        "token": issued.token,
        "expires_at_ms": int(issued.expires_at * 1000),
        "exchange": exchange,
        "market": market,
        "positions": account.get("positions", []),
        "note": "确认后：模式切换为 PAUSED，auto_trader 撤销所有挂单并以市价平掉全部持仓（仍经过风控与 kill switch）。",
    }


def confirm_flatten(conn: sqlite3.Connection, *, request_id: str, token: str, actor: str, exchange: str | None = None, market: str | None = None) -> dict:
    exchange = exchange or config.AUTO_EXCHANGE
    market = market or config.AUTO_MARKET
    try:
        nonce = verify_token(config.TOKEN_SECRET, token, action=ACTION_FLATTEN, payload=_flatten_payload(exchange, market))
        if nonce != request_id:
            raise TokenError("request_id 与 token 不匹配")
        db.consume_token_nonce(conn, nonce)
    except (TokenError, db.TokenAlreadyConsumedError) as exc:
        raise AutoTraderRequestError(f"token 校验失败：{exc}") from exc
    ctl.set_mode(conn, ctl.MODE_PAUSED, actor=actor, reason="一键平仓 / flatten all requested")
    value = ctl.request_flatten(conn, request_id=request_id, actor=actor, exchange=exchange, market=market)
    _audit(conn, request_id=request_id, actor=actor, action="auto_trader_flatten", payload=_flatten_payload(exchange, market), result={"requested": True})
    return {"accepted": True, "flatten": value, "mode": ctl.MODE_PAUSED}
