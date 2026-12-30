"""Strategy-parameter preview -> confirm flow.

Same two-step/token/audit-log contract as ``rebalance_service.py``. Every
submitted value is validated against the strategy's own
``StrategyParamSpec`` schema (type conversion + min/max bounds) before
being accepted into a preview, and the confirm step re-validates there
exists a strategy parameter of that name again (schemas can change between
preview and confirm if the strategy class itself changes, though not its
values) before calling ``Strategy.set_params``.

Nothing here can modify strategy source code, upload a file, or add a new
parameter that is not already declared by ``get_param_schema()`` -- there
is no file-write, no `exec`/`eval`, and no path that reaches the
filesystem. That is the product boundary ("仅参数，不可改代码逻辑")
enforced structurally, not just by convention.
"""
from __future__ import annotations

import sqlite3
import uuid
from decimal import Decimal, InvalidOperation

from web_dashboard.backend import config, db, risk_service, strategy_registry
from web_dashboard.backend.security import TokenError, issue_token, verify_token

ACTION_PARAMS = "params"


class ParamValidationError(Exception):
    pass


def _convert_and_validate(value_type: str, raw: str, min_value, max_value, name: str):
    try:
        if value_type == "decimal":
            value = Decimal(raw)
        elif value_type == "int":
            value = int(raw)
        elif value_type == "bool":
            value = raw.strip().lower() in ("1", "true", "yes", "on")
        else:
            value = raw
    except (InvalidOperation, ValueError) as exc:
        raise ParamValidationError(f"参数 {name!r} 的新值 {raw!r} 不是合法的 {value_type} 类型") from exc

    if value_type in ("decimal", "int"):
        if min_value is not None and value < min_value:
            raise ParamValidationError(f"参数 {name!r} 的新值 {value} 小于允许的最小值 {min_value}")
        if max_value is not None and value > max_value:
            raise ParamValidationError(f"参数 {name!r} 的新值 {value} 大于允许的最大值 {max_value}")
    return value


def _validate_changes(strategy, new_values: dict[str, str]) -> list[dict]:
    schema_by_name = {spec.name: spec for spec in strategy.get_param_schema()}
    current = strategy.get_params()
    changes = []
    for name, raw_value in new_values.items():
        spec = schema_by_name.get(name)
        if spec is None:
            raise ParamValidationError(f"未知的策略参数 {name!r}（不在该策略声明的参数 schema 中）")
        converted = _convert_and_validate(spec.value_type, raw_value, spec.min_value, spec.max_value, name)
        changes.append(
            {
                "name": name,
                "old_value": str(current.get(name, spec.default)),
                "new_value": str(converted),
                "value_type": spec.value_type,
            }
        )
    return changes


def preview_params(conn: sqlite3.Connection, *, actor: str, new_values: dict[str, str]) -> dict:
    request_id = str(uuid.uuid4())
    strategy = strategy_registry.load_strategy(conn)

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="params_preview",
        step="request",
        request_payload={"new_values": new_values},
    )

    changes = _validate_changes(strategy, new_values)  # raises ParamValidationError -> caller returns 400
    payload = {"strategy_name": strategy_registry.STRATEGY_NAME, "changes": changes}

    gate = risk_service.load_risk_gate(conn)
    risk_result = gate.evaluate_param_change(strategy_registry.STRATEGY_NAME, new_values)

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="params_preview",
        step="risk_check",
        request_payload=payload,
        risk_result={"passed": risk_result.passed, "reason": risk_result.reason},
    )

    issued = issue_token(
        config.TOKEN_SECRET,
        action=ACTION_PARAMS,
        payload=payload,
        ttl_seconds=config.PREVIEW_TOKEN_TTL_SECONDS,
        nonce=request_id,
    )

    return {
        "request_id": request_id,
        "token": issued.token,
        "expires_at_ms": int(issued.expires_at * 1000),
        "strategy_name": strategy_registry.STRATEGY_NAME,
        "changes": changes,
        "risk_result": {"passed": risk_result.passed, "reason": risk_result.reason},
    }


def confirm_params(conn: sqlite3.Connection, *, request_id: str, token: str, actor: str, new_values: dict[str, str]) -> dict:
    strategy = strategy_registry.load_strategy(conn)

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="params_confirm",
        step="request",
        request_payload={"new_values": new_values},
    )

    try:
        changes = _validate_changes(strategy, new_values)
    except ParamValidationError as exc:
        db.append_audit_log(
            conn, request_id=request_id, actor=actor, action_type="params_confirm", step="risk_check",
            request_payload={"new_values": new_values}, risk_result={"passed": False, "reason": str(exc)},
        )
        return {"request_id": request_id, "accepted": False, "risk_result": {"passed": False, "reason": str(exc)}, "applied_params": None, "error": str(exc)}

    payload = {"strategy_name": strategy_registry.STRATEGY_NAME, "changes": changes}

    try:
        nonce = verify_token(config.TOKEN_SECRET, token, action=ACTION_PARAMS, payload=payload)
        db.consume_token_nonce(conn, nonce)
    except (TokenError, db.TokenAlreadyConsumedError) as exc:
        db.append_audit_log(
            conn, request_id=request_id, actor=actor, action_type="params_confirm", step="risk_check",
            request_payload=payload, risk_result={"passed": False, "reason": f"token 校验失败：{exc}"},
        )
        return {"request_id": request_id, "accepted": False, "risk_result": {"passed": False, "reason": str(exc)}, "applied_params": None, "error": str(exc)}

    gate = risk_service.load_risk_gate(conn)
    risk_result = gate.evaluate_param_change(strategy_registry.STRATEGY_NAME, new_values)
    db.append_audit_log(
        conn, request_id=request_id, actor=actor, action_type="params_confirm", step="risk_check",
        request_payload=payload, risk_result={"passed": risk_result.passed, "reason": risk_result.reason},
    )

    if not risk_result.passed:
        risk_service.record_rejection_and_persist(conn, gate, risk_result.reason or "风控拒绝")
        db.append_audit_log(
            conn, request_id=request_id, actor=actor, action_type="params_confirm", step="execution",
            request_payload=payload, execution_result={"applied": False, "reason": "blocked_by_risk_check"},
        )
        return {"request_id": request_id, "accepted": False, "risk_result": {"passed": False, "reason": risk_result.reason}, "applied_params": None, "error": risk_result.reason}

    converted_values = {
        c["name"]: _convert_and_validate(
            c["value_type"], c["new_value"],
            None, None, c["name"],
        )
        for c in changes
    }
    strategy.set_params(converted_values)
    strategy_registry.save_strategy_params(conn, strategy)

    applied = {k: str(v) for k, v in strategy.get_params().items()}
    db.append_audit_log(
        conn, request_id=request_id, actor=actor, action_type="params_confirm", step="execution",
        request_payload=payload, execution_result={"applied": True, "applied_params": applied},
    )

    return {"request_id": request_id, "accepted": True, "risk_result": {"passed": True, "reason": None}, "applied_params": applied, "error": None}
