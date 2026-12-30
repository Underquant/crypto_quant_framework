"""The dashboard's API routes: read-only GETs + the two-step preview/confirm POSTs.

Mounted under ``/api/dashboard`` by ``main.py``. Every write endpoint
delegates its actual logic to ``rebalance_service``/``params_service`` --
this module only handles HTTP plumbing (request/response schemas, status
codes, the SQLite connection-per-request lifecycle).
"""
from __future__ import annotations

import time

from fastapi import APIRouter, Depends, HTTPException

from web_dashboard.backend.auth import require_api_token
from web_dashboard.backend import allocation_service, auto_trader_service, config, db, market_service, params_service, rebalance_service, risk_service, services
from web_dashboard.backend.schemas import (
    AllocationConfirmRequest,
    AllocationConfirmResponse,
    AllocationListResponse,
    AllocationPreviewRequest,
    AllocationPreviewResponse,
    AutoTraderFlattenConfirmRequest,
    AutoTraderModeRequest,
    AutoTraderPlanApproveRequest,
    AutoTraderPlanPreviewRequest,
    AutoTraderPlanRejectRequest,
    KillSwitchRequest,
    KillSwitchResponse,
    ParamsConfirmRequest,
    ParamsConfirmResponse,
    ParamsPreviewRequest,
    ParamsPreviewResponse,
    PerformanceOut,
    RebalanceConfirmRequest,
    RebalanceConfirmResponse,
    RebalancePreviewRequest,
    RebalancePreviewResponse,
    RiskStatusOut,
    StrategyParamsOut,
)

# Every route requires a valid bearer token (see auth.py; fails closed when unset).
router = APIRouter(prefix="/api/dashboard", tags=["dashboard"], dependencies=[Depends(require_api_token)])


def get_conn():
    # FastAPI runs this sync generator dependency (setup and teardown) in a threadpool
    # worker, but ``async def`` endpoints (e.g. rebalance_confirm) use the connection on
    # the event-loop thread. The connection is per-request and only ever used serially,
    # so disabling sqlite3's same-thread guard is safe here.
    with db.connect(config.SQLITE_PATH, check_same_thread=False) as conn:
        yield conn


# --------------------------------------------------------------------
# Read-only
# --------------------------------------------------------------------


@router.get("/performance", response_model=PerformanceOut)
def performance(exchange: str = "mock", conn=Depends(get_conn)):
    return services.get_performance(conn, exchange)


@router.get("/positions")
def positions(exchange: str = "mock", conn=Depends(get_conn)):
    return {
        "exchange": exchange,
        "positions": services.get_positions(conn, exchange),
        "balances": services.get_balances(conn, exchange),
        "target_vs_actual": services.get_target_vs_actual(conn, exchange),
    }


@router.get("/orders")
def orders(limit: int = 100, conn=Depends(get_conn)):
    return {"orders": services.get_orders(conn, limit=limit)}


@router.get("/trades")
def trades(limit: int = 100, conn=Depends(get_conn)):
    return {"trades": services.get_trades(conn, limit=limit)}


@router.get("/risk_status", response_model=RiskStatusOut)
def risk_status(conn=Depends(get_conn)):
    return services.get_risk_status(conn)


@router.get("/strategy_params", response_model=StrategyParamsOut)
def strategy_params(conn=Depends(get_conn)):
    return services.get_strategy_params(conn)


@router.get("/audit_log")
def audit_log(limit: int = 100, request_id: str | None = None, conn=Depends(get_conn)):
    return {"entries": db.list_audit_log(conn, limit=limit, request_id=request_id)}


# --------------------------------------------------------------------
# Market-wide public reference data (no credentials, no DB writes)
# --------------------------------------------------------------------


@router.get("/market/top10")
async def market_top10():
    return await market_service.market_data_service.get_top10()


@router.get("/market/equal_weight_kline")
async def market_equal_weight_kline(interval: str = "1h", limit: int | None = None):
    try:
        return await market_service.market_data_service.get_equal_weight_kline(interval=interval, limit=limit)
    except market_service.MarketDataError as exc:
        raise HTTPException(status_code=502, detail=str(exc)) from exc


# --------------------------------------------------------------------
# Manual kill switch (stop / resume trading)
# --------------------------------------------------------------------


@router.post("/kill_switch", response_model=KillSwitchResponse)
def kill_switch(body: KillSwitchRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    """Operator-triggered stop/resume -- the dashboard's own "人工点击停止" path.

    Routes through ``risk_service.set_trading_halted`` -> ``execution.kill_switch.set_halted``,
    the exact same shared flag every other halt trigger (reconciliation discrepancy,
    an ambiguous order after a network error) already flips -- so this action is
    immediately visible to ``get_risk_status``/the execution layer, and fires the same
    kill-switch notification every other trigger does (see ``execution/kill_switch.py``).
    """
    halted = risk_service.set_trading_halted(conn, halted=body.halted, actor=actor, reason=body.reason)
    db.append_audit_log(
        conn,
        request_id=f"kill_switch-{int(time.time() * 1000)}",
        actor=actor,
        action_type="kill_switch",
        step="execution",
        request_payload={"halted": body.halted, "reason": body.reason},
    )
    return KillSwitchResponse(trading_halted=halted, actor=actor, reason=body.reason)


# --------------------------------------------------------------------
# Rebalance preview / confirm
# --------------------------------------------------------------------


@router.post("/rebalance/preview", response_model=RebalancePreviewResponse)
def rebalance_preview(body: RebalancePreviewRequest, exchange: str = "mock", conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    result = rebalance_service.preview_rebalance(conn, exchange=exchange, actor=actor)
    result.pop("_payload", None)
    return result


@router.post("/rebalance/confirm", response_model=RebalanceConfirmResponse)
async def rebalance_confirm(body: RebalanceConfirmRequest, exchange: str = "mock", conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return await rebalance_service.confirm_rebalance(
        conn, request_id=body.request_id, token=body.token, actor=actor, exchange=exchange
    )


# --------------------------------------------------------------------
# Strategy-instance capital allocation: list + preview / confirm
# --------------------------------------------------------------------


@router.get("/allocations", response_model=AllocationListResponse)
def allocations(exchange: str | None = None, conn=Depends(get_conn)):
    return allocation_service.list_allocations(conn, exchange=exchange)


@router.post("/allocations/preview", response_model=AllocationPreviewResponse)
def allocations_preview(body: AllocationPreviewRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    try:
        return allocation_service.preview_allocation(
            conn,
            actor=actor,
            instance_id=body.instance_id,
            notional_allocation=body.notional_allocation,
            strategy_name=body.strategy_name,
            exchange=body.exchange,
            symbols=body.symbols,
            params=body.params,
            enabled=body.enabled,
        )
    except allocation_service.AllocationRequestError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@router.post("/allocations/confirm", response_model=AllocationConfirmResponse)
def allocations_confirm(body: AllocationConfirmRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    # body.* must equal what was actually previewed -- verify_token() inside
    # confirm_allocation rejects any mismatch, forcing a fresh preview. There is no
    # path here that writes strategy_instances without first going through
    # preview_allocation's token issuance.
    return allocation_service.confirm_allocation(
        conn,
        request_id=body.request_id,
        token=body.token,
        actor=actor,
        instance_id=body.instance_id,
        notional_allocation=body.notional_allocation,
        strategy_name=body.strategy_name,
        exchange=body.exchange,
        symbols=body.symbols,
        params=body.params,
        enabled=body.enabled,
    )


# --------------------------------------------------------------------
# Strategy params preview / confirm
# --------------------------------------------------------------------


@router.post("/params/preview", response_model=ParamsPreviewResponse)
def params_preview(body: ParamsPreviewRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    try:
        return params_service.preview_params(conn, actor=actor, new_values=body.new_values)
    except params_service.ParamValidationError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@router.post("/params/confirm", response_model=ParamsConfirmResponse)
def params_confirm(body: ParamsConfirmRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    # body.new_values must equal what was actually previewed -- verify_token()
    # inside confirm_params rejects any mismatch, forcing a fresh preview.
    return params_service.confirm_params(conn, request_id=body.request_id, token=body.token, actor=actor, new_values=body.new_values)


# --------------------------------------------------------------------
# Automatic trading runner (execution/auto_trader.py): status, mode, plan
# approval (APPROVAL mode), flatten all. The runner is a separate process; these
# endpoints only change shared SQLite state that it polls.
# --------------------------------------------------------------------


def _auto_call(fn, *args, **kwargs):
    try:
        return fn(*args, **kwargs)
    except auto_trader_service.AutoTraderRequestError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@router.get("/auto_trader/status")
def auto_trader_status(exchange: str | None = None, market: str | None = None, conn=Depends(get_conn)):
    return auto_trader_service.get_status(conn, exchange=exchange, market=market)


@router.post("/auto_trader/mode")
def auto_trader_mode(body: AutoTraderModeRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return _auto_call(auto_trader_service.set_mode, conn, mode=body.mode, actor=actor, reason=body.reason)


@router.post("/auto_trader/plan/preview")
def auto_trader_plan_preview(body: AutoTraderPlanPreviewRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return _auto_call(auto_trader_service.preview_plan_approval, conn, plan_id=body.plan_id, actor=actor)


@router.post("/auto_trader/plan/approve")
def auto_trader_plan_approve(body: AutoTraderPlanApproveRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return _auto_call(auto_trader_service.approve_plan, conn, plan_id=body.plan_id, token=body.token, actor=actor)


@router.post("/auto_trader/plan/reject")
def auto_trader_plan_reject(body: AutoTraderPlanRejectRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return _auto_call(auto_trader_service.reject_plan, conn, plan_id=body.plan_id, actor=actor, reason=body.reason)


@router.post("/auto_trader/flatten/preview")
def auto_trader_flatten_preview(conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return _auto_call(auto_trader_service.preview_flatten, conn, actor=actor)


@router.post("/auto_trader/flatten/confirm")
def auto_trader_flatten_confirm(body: AutoTraderFlattenConfirmRequest, conn=Depends(get_conn), actor: str = Depends(require_api_token)):
    return _auto_call(auto_trader_service.confirm_flatten, conn, request_id=body.request_id, token=body.token, actor=actor)
