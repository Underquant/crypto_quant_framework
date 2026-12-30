"""Strategy-instance capital-allocation preview -> confirm flow.

This is the service layer the delegated objective and ``strategy/MULTI_STRATEGY_DESIGN.md``
\u00a72.2/\u00a75 both point at by name as missing: ``strategy/allocation.py``'s
``StrategyInstance``/``validate_allocation_sum`` and ``execution/storage.py``'s
``upsert_strategy_instance``/``get_strategy_instance_row``/``list_strategy_instance_rows``
were already implemented and independently correct, but nothing in ``web_dashboard/``
ever called them -- there was no HTTP route, no service, no UI. This module is that
missing glue, built to the exact same preview->confirm/HMAC-token/audit-log contract
``rebalance_service.py`` and ``params_service.py`` already use (see
``web_dashboard/README.md`` \u00a73), not a second safety mechanism.

Where the data comes from, and why one further design decision was necessary
-----------------------------------------------------------------------------
``validate_allocation_sum`` needs an ``account_notional_cap`` (the account's total
available capital, that every strategy instance's allocation must collectively fit
under). This dashboard's only candidate source for that number is the same one
``services.get_balances``/``services.get_performance`` already use: the latest row in
``account_snapshots`` for the relevant exchange. ``web_dashboard/README.md`` \u00a77 item 2
now documents that writer: ``execution.reconciliation.Reconciler.reconcile_once()``
persists one ``account_snapshots`` row per pass. That still leaves a real "no
snapshot yet" state, though -- a fresh deployment, or any exchange reconciliation has
never run against -- so this is not a corner case to special-case away, it is the
default state until an operator/scheduler runs reconciliation at least once.

``strategy.allocation.validate_allocation_sum`` treats ``account_notional_cap=None``
as "no cap configured, always pass" -- correct for an *operator opt-out* (same
convention as every other limit in ``risk/interfaces.py``'s ``exceeds_limit``), but
wrong here: a missing snapshot is not an operator deciding "no limit", it is this
dashboard simply not knowing the account's real available funds. Silently passing
every allocation request through in that state would make the very safety check this
feature exists to provide disappear exactly when the data to run it honestly isn't
there. So this module never calls ``validate_allocation_sum`` with a ``None`` cap:
when no snapshot exists, :func:`account_notional_cap` reports that explicitly and
:func:`_evaluate` constructs its own failing ``risk_result`` with a reason that says
exactly why, instead of asking the risk function to guess. See
``web_dashboard/README.md`` for the fuller write-up of this choice and its
trade-off (an operator cannot register/adjust any allocation at all until
``execution.reconciliation.Reconciler.reconcile_once()`` has run at least once for the
relevant exchange and written a row to ``account_snapshots``).

Only ``enabled`` instances count against the cap (mirrors
``execution.storage.sum_allocated_notional``'s own ``enabled_only=True`` convention,
not a new rule invented here) -- a disabled instance has deliberately stopped trading,
so reserving capital against it would make the dashboard reject an otherwise-safe
change for no live risk reason.
"""
from __future__ import annotations

import sqlite3
import time
import uuid
from decimal import Decimal, InvalidOperation
from typing import Any

from execution import storage as execution_storage
from strategy.allocation import StrategyInstance, validate_allocation_sum
from web_dashboard.backend import config, db, services
from web_dashboard.backend.security import TokenError, issue_token, verify_token

ACTION_ALLOCATION = "allocation_set"


class AllocationRequestError(Exception):
    """A structurally invalid allocation request (unparsable amount, missing
    required fields for a brand-new instance, ...) -- a 400, not a risk rejection.
    Same split as ``params_service.ParamValidationError``."""


def _parse_decimal(raw: str, name: str) -> Decimal:
    try:
        return Decimal(raw)
    except InvalidOperation as exc:
        raise AllocationRequestError(f"{name} \u7684\u503c {raw!r} \u4e0d\u662f\u5408\u6cd5\u7684\u5341\u8fdb\u5236\u6570\u5b57") from exc


# ---------------------------------------------------------------------------
# Where account_notional_cap comes from (see module docstring).
# ---------------------------------------------------------------------------


def account_notional_cap(conn: sqlite3.Connection, exchange: str) -> tuple[Decimal | None, str]:
    """Return ``(cap, source_label)`` for ``exchange``.

    ``cap`` is the sum of every asset's ``free`` balance in the latest
    ``account_snapshots`` row for ``exchange`` -- "cash currently free to deploy",
    deliberately not ``free + locked`` (capital already committed to open orders isn't
    available to allocate to a strategy instance) and deliberately not the
    mark-to-market equity ``services.get_performance`` computes (that includes
    existing position notional, which is a different question from "how much
    uncommitted capital is there to hand out"). Like every other number this
    dashboard derives from ``account_snapshots``, it does not attempt cross-asset FX
    conversion -- a multi-quote-asset account's cap will be under/over-stated exactly
    the way ``services.get_performance``'s docstring already discloses for equity.

    ``cap is None`` (source ``"unavailable_no_account_snapshot"``) means there is no
    snapshot at all for this exchange -- NOT "no cap configured". Callers must not
    treat that the way ``risk/interfaces.py``'s ``exceeds_limit`` treats an operator's
    own ``None`` (as "always pass"); see module docstring.
    """
    snap = services._latest_snapshot(conn, exchange)
    if snap is None:
        return None, "unavailable_no_account_snapshot"
    balances = [services._balance_from_dict(b) for b in snap["balances_json"]]
    free_total = sum((b.free for b in balances), Decimal("0"))
    return free_total, "account_snapshots_free_balance"


def _existing_allocation_map(conn: sqlite3.Connection) -> dict[str, Decimal]:
    """Every *enabled* instance's current allocation, instance_id -> Decimal -- the
    ``existing`` argument ``strategy.allocation.validate_allocation_sum`` expects.
    Scoped across ALL exchanges on purpose: ``validate_allocation_sum`` itself has no
    exchange concept (``strategy/allocation.py`` sums whatever dict it is handed), so
    narrowing this to one exchange here would silently under-count a cross-exchange
    account's true committed capital. Today every instance in this project's sample
    data uses the same ``mock`` exchange, so this does not yet matter in practice, but
    the scoping choice is deliberate, not an oversight.
    """
    rows = execution_storage.list_strategy_instance_rows(conn, enabled_only=True)
    return {row["instance_id"]: Decimal(str(row["notional_allocation"])) for row in rows}


def _resolve_instance_fields(
    conn: sqlite3.Connection,
    *,
    instance_id: str,
    strategy_name: str | None,
    exchange: str | None,
    symbols: list[str] | None,
    params: dict[str, str] | None,
    enabled: bool | None,
) -> tuple[dict[str, Any], bool]:
    """Merge the request against any existing row for ``instance_id``.

    Returns ``(resolved_fields, is_new)``. For a brand-new ``instance_id``,
    ``strategy_name``/``exchange``/``symbols`` are REQUIRED -- there is no sensible
    default for "which strategy class, which exchange, which tradable symbols" the way
    there is for an allocation amount (0 is a valid "unallocated so far" default, but
    inventing a strategy_name/exchange would be pure fabrication). For an existing
    ``instance_id``, any field left ``None`` reuses the currently-persisted value, so
    a pure allocation-amount adjustment does not have to restate the whole record.
    """
    existing = execution_storage.get_strategy_instance_row(conn, instance_id)
    is_new = existing is None
    if is_new:
        if not strategy_name or not exchange or not symbols:
            raise AllocationRequestError(
                "\u65b0\u589e\u7b56\u7565\u5b9e\u4f8b\u5fc5\u987b\u63d0\u4f9b strategy_name\u3001exchange\u3001symbols"
                "\uff08\u8c03\u6574\u5df2\u6709\u5b9e\u4f8b\u7684\u5206\u914d\u53ef\u4ee5\u7701\u7565\uff0c\u4f1a\u6cbf\u7528\u5df2\u4fdd\u5b58\u7684\u503c\uff09"
            )
        return (
            {
                "strategy_name": strategy_name,
                "exchange": exchange,
                "symbols": list(symbols),
                "params": dict(params or {}),
                "enabled": True if enabled is None else bool(enabled),
            },
            True,
        )
    return (
        {
            "strategy_name": strategy_name if strategy_name is not None else existing["strategy_name"],
            "exchange": exchange if exchange is not None else existing["exchange"],
            "symbols": list(symbols) if symbols is not None else list(existing["symbols"]),
            "params": dict(params) if params is not None else dict(existing["params"]),
            "enabled": bool(enabled) if enabled is not None else bool(existing["enabled"]),
        },
        False,
    )


def _build_payload(instance_id: str, fields: dict[str, Any], requested_allocation: Decimal, is_new: bool) -> dict:
    """The exact content preview issues a token for and confirm must reproduce
    identically from live state -- same role as ``rebalance_service``'s
    ``_planned_orders_payload`` / ``params_service``'s ``changes`` payload."""
    return {
        "instance_id": instance_id,
        "is_new": is_new,
        "strategy_name": fields["strategy_name"],
        "exchange": fields["exchange"],
        "symbols": fields["symbols"],
        "params": fields["params"],
        "notional_allocation": str(requested_allocation),
        "enabled": fields["enabled"],
    }


def _evaluate(
    conn: sqlite3.Connection, *, instance_id: str, requested_allocation: Decimal, exchange: str
) -> tuple[dict, dict]:
    """Run the allocation-sum check against *live* state. Returns
    ``(risk_result_dict, cap_info_dict)``, both JSON-safe for the audit log / API
    response. See module docstring for why a missing cap is a hand-built rejection
    rather than a call into ``validate_allocation_sum`` with ``account_notional_cap=None``.
    """
    cap, cap_source = account_notional_cap(conn, exchange)
    existing_map = _existing_allocation_map(conn)

    if cap is None:
        risk_result = {
            "passed": False,
            "reason": (
                f"\u65e0\u6cd5\u786e\u5b9a\u4ea4\u6613\u6240 {exchange!r} \u7684\u8d26\u6237\u53ef\u7528\u8d44\u91d1"
                "\u2014\u2014account_snapshots \u8868\u6ca1\u6709\u8be5\u4ea4\u6613\u6240\u7684\u5feb\u7167\u3002"
                "\u8fd9\u5f20\u8868\u7531 execution.reconciliation.Reconciler.reconcile_once() "
                "\u5728\u6bcf\u6b21\u5bf9\u8d26\u65f6\u81ea\u52a8\u5199\u5165"
                "\uff08\u89c1 execution/README.md\u300c\u5bf9\u8d26\u300d\u4e00\u8282\uff09\uff0c"
                "\u4f46\u5728\u4ece\u672a\u5bf9\u8d26\u8fc7\u7684\u60c5\u51b5\u4e0b"
                "\uff08\u4f8b\u5982\u7cfb\u7edf\u521a\u542f\u52a8\u3001\u5c1a\u672a\u8fd0\u884c\u8fc7\u4efb\u4f55\u4e00\u6b21 reconcile_once()\uff09"
                "\u8be5\u8868\u4ecd\u7136\u4e3a\u7a7a\u3002"
                "\u4e3a\u907f\u514d\u5728\u4e0d\u77e5\u9053\u8d26\u6237\u771f\u5b9e\u53ef\u7528\u8d44\u91d1\u7684\u60c5\u51b5\u4e0b\u63a5\u53d7/\u62d2\u7edd\u5206\u914d\uff0c"
                "\u6b64\u5904\u660e\u786e\u62d2\u7edd\u672c\u6b21\u5206\u914d\u53d8\u66f4\uff0c\u800c\u4e0d\u662f\u5047\u88c5\u6ca1\u6709\u4e0a\u9650\u653e\u884c"
                "\u2014\u2014\u8bf7\u5148\u5bf9\u8be5\u4ea4\u6613\u6240\u6210\u529f\u8fd0\u884c\u4e00\u6b21\u5bf9\u8d26"
                "\uff08Reconciler.reconcile_once()\uff09\uff0c\u786e\u8ba4 account_snapshots "
                "\u5df2\u6709\u6700\u65b0\u5feb\u7167\u540e\u518d\u91cd\u8bd5\u3002"
            ),
        }
    else:
        result = validate_allocation_sum(
            existing_map,
            instance_id=instance_id,
            requested_allocation=requested_allocation,
            account_notional_cap=cap,
        )
        risk_result = {"passed": result.passed, "reason": result.reason}

    other_total = sum((v for k, v in existing_map.items() if k != instance_id), Decimal("0"))
    cap_info = {
        "account_notional_cap": str(cap) if cap is not None else None,
        "account_notional_cap_source": cap_source,
        "other_instances_total_allocated": str(other_total),
        "total_allocated_after": str(other_total + requested_allocation),
    }
    return risk_result, cap_info


# ---------------------------------------------------------------------------
# Read-only: list every instance + its allocation / share of the account cap.
# ---------------------------------------------------------------------------


def list_allocations(conn: sqlite3.Connection, *, exchange: str | None = None) -> dict:
    rows = execution_storage.list_strategy_instance_rows(conn, exchange=exchange)
    cap_exchange = exchange or "mock"
    cap, cap_source = account_notional_cap(conn, cap_exchange)

    enabled_total = sum((Decimal(str(r["notional_allocation"])) for r in rows if r["enabled"]), Decimal("0"))

    out = []
    for row in rows:
        allocation = Decimal(str(row["notional_allocation"]))
        pct: str | None = None
        if cap is not None and cap > 0:
            pct = str((allocation / cap * 100).quantize(Decimal("0.01")))
        out.append(
            {
                "instance_id": row["instance_id"],
                "strategy_name": row["strategy_name"],
                "exchange": row["exchange"],
                "symbols": row["symbols"],
                "params": row["params"],
                "notional_allocation": str(allocation),
                "enabled": bool(row["enabled"]),
                "created_at_ms": row["created_at_ms"],
                "updated_at_ms": row["updated_at_ms"],
                "pct_of_account_cap": pct,
            }
        )

    return {
        "instances": out,
        "total_allocated": str(enabled_total),
        "account_notional_cap": str(cap) if cap is not None else None,
        "account_notional_cap_source": cap_source,
    }


# ---------------------------------------------------------------------------
# Preview -> confirm (covers both "register a new instance's allocation" and
# "adjust an existing instance's allocation" -- the same operation, differing only
# in whether strategy_name/exchange/symbols must be supplied fresh or are reused
# from the existing row; see _resolve_instance_fields).
# ---------------------------------------------------------------------------


def preview_allocation(
    conn: sqlite3.Connection,
    *,
    actor: str,
    instance_id: str,
    notional_allocation: str,
    strategy_name: str | None = None,
    exchange: str | None = None,
    symbols: list[str] | None = None,
    params: dict[str, str] | None = None,
    enabled: bool | None = None,
) -> dict:
    request_id = str(uuid.uuid4())

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="allocation_preview",
        step="request",
        request_payload={
            "instance_id": instance_id,
            "notional_allocation": notional_allocation,
            "strategy_name": strategy_name,
            "exchange": exchange,
            "symbols": symbols,
            "params": params,
            "enabled": enabled,
        },
    )

    requested = _parse_decimal(notional_allocation, "notional_allocation")
    if requested < 0:
        raise AllocationRequestError(f"notional_allocation \u4e0d\u80fd\u4e3a\u8d1f\u6570\uff0c\u6536\u5230 {requested}")

    fields, is_new = _resolve_instance_fields(
        conn,
        instance_id=instance_id,
        strategy_name=strategy_name,
        exchange=exchange,
        symbols=symbols,
        params=params,
        enabled=enabled,
    )  # raises AllocationRequestError -> caller (routes.py) returns 400, same as params_service

    payload = _build_payload(instance_id, fields, requested, is_new)
    risk_result, cap_info = _evaluate(
        conn, instance_id=instance_id, requested_allocation=requested, exchange=fields["exchange"]
    )

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="allocation_preview",
        step="risk_check",
        request_payload={**payload, **cap_info},
        risk_result=risk_result,
    )

    issued = issue_token(
        config.TOKEN_SECRET,
        action=ACTION_ALLOCATION,
        payload=payload,
        ttl_seconds=config.PREVIEW_TOKEN_TTL_SECONDS,
        nonce=request_id,
    )

    return {
        "request_id": request_id,
        "token": issued.token,
        "expires_at_ms": int(issued.expires_at * 1000),
        "is_new": is_new,
        "instance_preview": payload,
        "risk_result": risk_result,
        **cap_info,
    }


def confirm_allocation(
    conn: sqlite3.Connection,
    *,
    request_id: str,
    token: str,
    actor: str,
    instance_id: str,
    notional_allocation: str,
    strategy_name: str | None = None,
    exchange: str | None = None,
    symbols: list[str] | None = None,
    params: dict[str, str] | None = None,
    enabled: bool | None = None,
) -> dict:
    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="allocation_confirm",
        step="request",
        request_payload={
            "instance_id": instance_id,
            "notional_allocation": notional_allocation,
            "strategy_name": strategy_name,
            "exchange": exchange,
            "symbols": symbols,
            "params": params,
            "enabled": enabled,
            "token_present": bool(token),
        },
    )

    try:
        requested = _parse_decimal(notional_allocation, "notional_allocation")
        if requested < 0:
            raise AllocationRequestError(f"notional_allocation \u4e0d\u80fd\u4e3a\u8d1f\u6570\uff0c\u6536\u5230 {requested}")
        fields, is_new = _resolve_instance_fields(
            conn,
            instance_id=instance_id,
            strategy_name=strategy_name,
            exchange=exchange,
            symbols=symbols,
            params=params,
            enabled=enabled,
        )
    except AllocationRequestError as exc:
        db.append_audit_log(
            conn,
            request_id=request_id,
            actor=actor,
            action_type="allocation_confirm",
            step="risk_check",
            request_payload={"instance_id": instance_id},
            risk_result={"passed": False, "reason": str(exc)},
        )
        return {
            "request_id": request_id,
            "accepted": False,
            "risk_result": {"passed": False, "reason": str(exc)},
            "instance": None,
            "error": str(exc),
        }

    payload = _build_payload(instance_id, fields, requested, is_new)

    try:
        nonce = verify_token(config.TOKEN_SECRET, token, action=ACTION_ALLOCATION, payload=payload)
        db.consume_token_nonce(conn, nonce)
    except (TokenError, db.TokenAlreadyConsumedError) as exc:
        db.append_audit_log(
            conn,
            request_id=request_id,
            actor=actor,
            action_type="allocation_confirm",
            step="risk_check",
            request_payload=payload,
            risk_result={"passed": False, "reason": f"token \u6821\u9a8c\u5931\u8d25\uff1a{exc}"},
        )
        return {
            "request_id": request_id,
            "accepted": False,
            "risk_result": {"passed": False, "reason": str(exc)},
            "instance": None,
            "error": str(exc),
        }

    # Re-run the sum check against LIVE state -- never trust preview's cached
    # result, exactly like rebalance_service/params_service re-check risk at confirm
    # time (preview-time numbers can be stale: another instance's allocation may have
    # changed, or account_snapshots may have gained/lost its latest row, in between).
    risk_result, cap_info = _evaluate(
        conn, instance_id=instance_id, requested_allocation=requested, exchange=fields["exchange"]
    )
    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="allocation_confirm",
        step="risk_check",
        request_payload={**payload, **cap_info},
        risk_result=risk_result,
    )

    if not risk_result["passed"]:
        db.append_audit_log(
            conn,
            request_id=request_id,
            actor=actor,
            action_type="allocation_confirm",
            step="execution",
            request_payload=payload,
            execution_result={"applied": False, "reason": "blocked_by_allocation_check"},
        )
        return {
            "request_id": request_id,
            "accepted": False,
            "risk_result": risk_result,
            "instance": None,
            "error": risk_result["reason"],
        }

    now_ms = int(time.time() * 1000)
    existing_row = execution_storage.get_strategy_instance_row(conn, instance_id)
    created_at_ms = existing_row["created_at_ms"] if existing_row is not None else now_ms

    instance = StrategyInstance(
        instance_id=instance_id,
        strategy_name=fields["strategy_name"],
        exchange=fields["exchange"],
        symbols=tuple(fields["symbols"]),
        notional_allocation=requested,
        params=dict(fields["params"]),
        enabled=bool(fields["enabled"]),
        created_at_ms=created_at_ms,
        updated_at_ms=now_ms,
    )
    # The only call in this module that mutates strategy_instances -- everything
    # above this line is read-only computation. upsert_strategy_instance() itself
    # does not re-validate the sum (see its own docstring); this module is exactly
    # the caller it expects to have already done so, immediately above.
    execution_storage.upsert_strategy_instance(conn, instance)

    applied_row = execution_storage.get_strategy_instance_row(conn, instance_id)
    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="allocation_confirm",
        step="execution",
        request_payload=payload,
        execution_result={"applied": True, "instance": applied_row},
    )

    return {
        "request_id": request_id,
        "accepted": True,
        "risk_result": risk_result,
        "instance": applied_row,
        "error": None,
    }
