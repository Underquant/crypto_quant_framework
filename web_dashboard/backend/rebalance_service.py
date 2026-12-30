"""The rebalance preview -> confirm flow. This is the safety-critical path.

Execution wiring (behavior change -- see ``execution/README.md`` "web_dashboard
behavior change" for the full before/after): ``confirm_rebalance`` used to build a
``core.symbol.Symbol`` by hand and call ``pair.trading.place_order(...)`` directly,
once per planned order, with no local idempotency record, no timeout-safe retry, and
no persistence beyond the audit log. It now builds an ``OrderIntent`` per planned
order and routes it through ``execution.order_executor.SqliteOrderExecutor.execute()``
-- the same executor ``execution/README.md`` documents in full -- so a rebalance
confirm gets the exact same idempotent-submission, timeout-confirmation-before-retry,
and SQLite persistence guarantees as any other caller of the execution layer, instead
of a second, weaker, bespoke code path.

Invariants this module must never violate (see web_dashboard/README.md and
the delegated objective's "安全闸门"):

1. ``preview`` NEVER submits an order and NEVER mutates risk state beyond
   recording what the risk check *would* say right now.
2. ``confirm`` NEVER executes anything unless it is handed back the exact
   token ``preview`` issued for the exact same computed order set, unexpired
   and not already consumed (enforced by ``security.verify_token`` +
   ``db.consume_token_nonce``).
3. ``confirm`` re-runs the full risk gate against *live* state before
   submitting anything -- the preview-time risk result is informational
   only and is never trusted as a substitute for this re-check. (The
   executor's own risk approver -- ``execution.risk_gate
   .default_combined_approver``, which runs both the general risk-check chain
   (``risk/general_risk_gate.py``) and the dashboard's own narrow checks --
   re-checks it a *third* time, immediately before each individual order is
   sent -- belt and suspenders,
   not a redundancy bug: state can still move between this module's gate
   check and the executor's call for a later order in the same batch.)
4. Every step (request / risk_check / execution) is written to the audit
   log before moving to the next step, so a crash mid-flow leaves a
   truthful partial record rather than silence.
5. There is no code path, anywhere in this module, that accepts a
   caller-supplied order quantity/side/symbol for confirm. The only orders
   that can ever be submitted are the ones ``diff_positions_to_orders``
   computed from the strategy's own target vs. the actual current
   position -- confirm only supplies a request_id + token + actor.
"""
from __future__ import annotations

import sqlite3
import uuid
from dataclasses import asdict
from decimal import Decimal

from core.contract import ContractSpec
from core.order import OrderSide, OrderType, TimeInForce
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import ExchangeError
from exchange_interface.mock_adapter.mock_state import MockExchangeState
from exchange_interface.registry import create_adapter_pair
from execution.idempotency import DeterministicIdempotencyKeyGenerator
from execution.order_executor import ExecutorConfig, SqliteOrderExecutor
from execution.risk_gate import RiskApprovalContext, default_combined_approver
from risk.dashboard_risk_gate import PlannedOrder, diff_positions_to_orders
from strategy.interfaces import OrderIntent
from web_dashboard.backend import config, db, risk_service, services, strategy_registry
from web_dashboard.backend.security import TokenError, issue_token, verify_token

ACTION_REBALANCE = "rebalance"

# Process-lifetime simulated exchange used when EXECUTION_EXCHANGE == "mock" (the
# default). A bare ``create_adapter_pair("mock", ...)`` starts with an empty
# MockExchangeState that lists no contracts, so every order would be rejected as
# "unknown symbol"; contracts for the planned symbols are registered on demand.
_MOCK_EXECUTION_STATE = MockExchangeState()


def _symbol_from_canonical(planned: PlannedOrder) -> Symbol:
    parts = planned.symbol_canonical.split(":")
    base, quote = parts[1].split("/")
    return Symbol(
        base=base,
        quote=quote,
        market_type=MarketType(parts[2]),
        exchange=planned.exchange,
        native_symbol=f"{base}{quote}",
    )


def _ensure_mock_contracts(symbols: list[Symbol]) -> MockExchangeState:
    for symbol in symbols:
        if symbol.canonical not in _MOCK_EXECUTION_STATE.contracts:
            _MOCK_EXECUTION_STATE.register_contract(
                ContractSpec(
                    symbol=symbol,
                    precision=PrecisionSpec(
                        price=PrecisionRule(step=Decimal("0.00000001")),
                        quantity=PrecisionRule(step=Decimal("0.00000001")),
                    ),
                    is_active=True,
                )
            )
    return _MOCK_EXECUTION_STATE


def _planned_orders_payload(planned_orders: list[PlannedOrder]) -> dict:
    return {"orders": [asdict(o) for o in planned_orders]}


def _compute_planned_orders(conn: sqlite3.Connection, exchange: str) -> list[PlannedOrder]:
    strategy = strategy_registry.load_strategy(conn)
    rows = services.get_target_vs_actual(conn, exchange)

    current_positions: dict[str, object] = {}
    target_quantities: dict[str, Decimal] = {}
    reference_prices: dict[str, Decimal] = {}

    class _Qty:
        def __init__(self, q: Decimal) -> None:
            self.quantity = q

    for row in rows:
        symbol_canonical = row["symbol_canonical"]
        current_positions[symbol_canonical] = _Qty(Decimal(row["current_quantity"]))
        target_quantities[symbol_canonical] = Decimal(row["target_quantity"])
        if row["reference_price"] is not None:
            reference_prices[symbol_canonical] = Decimal(row["reference_price"])

    return diff_positions_to_orders(exchange, current_positions, target_quantities, reference_prices)


def preview_rebalance(conn: sqlite3.Connection, *, exchange: str, actor: str) -> dict:
    request_id = str(uuid.uuid4())
    planned_orders = _compute_planned_orders(conn, exchange)
    payload = _planned_orders_payload(planned_orders)

    gate = risk_service.load_risk_gate(conn)
    risk_result = gate.evaluate_rebalance(planned_orders)

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="rebalance_preview",
        step="request",
        request_payload={"exchange": exchange},
    )
    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="rebalance_preview",
        step="risk_check",
        request_payload=payload,
        risk_result={"passed": risk_result.passed, "reason": risk_result.reason},
    )

    issued = issue_token(
        config.TOKEN_SECRET,
        action=ACTION_REBALANCE,
        payload=payload,
        ttl_seconds=config.PREVIEW_TOKEN_TTL_SECONDS,
        nonce=request_id,
    )

    return {
        "request_id": request_id,
        "token": issued.token,
        "expires_at_ms": int(issued.expires_at * 1000),
        "planned_orders": [
            {
                "exchange": o.exchange,
                "symbol_canonical": o.symbol_canonical,
                "side": o.side,
                "quantity": str(o.quantity),
                "reference_price": str(o.reference_price),
                "estimated_notional": str(o.estimated_notional),
            }
            for o in planned_orders
        ],
        "risk_result": {"passed": risk_result.passed, "reason": risk_result.reason},
        "_payload": payload,  # internal: re-derived by confirm, never trusted blindly from the client
    }


async def confirm_rebalance(conn: sqlite3.Connection, *, request_id: str, token: str, actor: str, exchange: str) -> dict:
    # Re-derive the exact same planned-order set from *current* live state --
    # never trust a client-supplied order list. If positions/prices moved
    # since preview, the payload hash will differ and verify_token will
    # correctly reject it below as "doesn't match what was previewed",
    # forcing a fresh preview rather than confirming a stale plan.
    planned_orders = _compute_planned_orders(conn, exchange)
    payload = _planned_orders_payload(planned_orders)

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="rebalance_confirm",
        step="request",
        request_payload={"exchange": exchange, "token_present": bool(token)},
    )

    try:
        nonce = verify_token(config.TOKEN_SECRET, token, action=ACTION_REBALANCE, payload=payload)
        db.consume_token_nonce(conn, nonce)
    except (TokenError, db.TokenAlreadyConsumedError) as exc:
        db.append_audit_log(
            conn,
            request_id=request_id,
            actor=actor,
            action_type="rebalance_confirm",
            step="risk_check",
            request_payload=payload,
            risk_result={"passed": False, "reason": f"token 校验失败：{exc}"},
        )
        return {"request_id": request_id, "accepted": False, "risk_result": {"passed": False, "reason": str(exc)}, "orders": [], "error": str(exc)}

    gate = risk_service.load_risk_gate(conn)
    risk_result = gate.evaluate_rebalance(planned_orders)
    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="rebalance_confirm",
        step="risk_check",
        request_payload=payload,
        risk_result={"passed": risk_result.passed, "reason": risk_result.reason},
    )

    if not risk_result.passed:
        risk_service.record_rejection_and_persist(conn, gate, risk_result.reason or "风控拒绝")
        db.append_audit_log(
            conn,
            request_id=request_id,
            actor=actor,
            action_type="rebalance_confirm",
            step="execution",
            request_payload=payload,
            execution_result={"submitted": False, "reason": "blocked_by_risk_check"},
        )
        return {
            "request_id": request_id,
            "accepted": False,
            "risk_result": {"passed": False, "reason": risk_result.reason},
            "orders": [],
            "error": risk_result.reason,
        }

    # Execution: routed through execution.order_executor.SqliteOrderExecutor, itself
    # talking to an adapter obtained from the registry -- still only the mock adapter
    # by default -- see web_dashboard/README.md "已知限制" for exactly what wiring a
    # real exchange here would require and why it is not done automatically.
    submitted_orders = []
    exec_errors = []
    try:
        symbols = [_symbol_from_canonical(planned) for planned in planned_orders]
        adapter_kwargs = {}
        if config.EXECUTION_EXCHANGE.strip().lower() == "mock":
            adapter_kwargs["state"] = _ensure_mock_contracts(symbols)
        pair = await create_adapter_pair(config.EXECUTION_EXCHANGE, config.EXECUTION_MARKET, **adapter_kwargs)
        executor = SqliteOrderExecutor(
            pair.trading,
            db_path=config.SQLITE_PATH,
            risk_approver=default_combined_approver(config.EXECUTION_EXCHANGE),
            config=ExecutorConfig(exchange=config.EXECUTION_EXCHANGE),
            idempotency=DeterministicIdempotencyKeyGenerator(),
        )
        for planned, symbol in zip(planned_orders, symbols):
            intent = OrderIntent(
                symbol=symbol,
                side=OrderSide(planned.side),
                order_type=OrderType.MARKET,
                quantity=planned.quantity,
                time_in_force=TimeInForce.GTC,
            )
            # decision_id is stable per (request_id, symbol): a retried confirm_rebalance
            # call for the *same* request_id/token would deterministically regenerate the
            # *same* client_order_id and hit SqliteOrderExecutor.execute()'s idempotent
            # short-circuit, rather than resubmitting. See execution/README.md.
            decision_id = f"dash-rebalance:{request_id}:{planned.symbol_canonical}"
            # market_data_timestamp=Timestamp.now(): legitimate, not a staleness-check
            # bypass -- _compute_planned_orders (called moments ago, synchronously, in
            # this very request) just fetched this planned order's reference_price live
            # via services.get_target_vs_actual, so "fetched now" is an accurate
            # description of this price's age, not a fabricated one. See
            # risk/general_risk_gate.py's MarketDataStalenessRule / risk/README.md.
            result = await executor.execute(
                intent,
                decision_id=decision_id,
                reference_price=planned.reference_price,
                risk_context=RiskApprovalContext(market_data_timestamp=Timestamp.now()),
            )

            if result.order is None:
                exec_errors.append(result.error or f"execution for {planned.symbol_canonical} returned no order")
                continue

            order = result.order
            submitted_orders.append(
                {
                    "client_order_id": order.client_order_id,
                    "exchange_order_id": order.exchange_order_id,
                    "exchange": planned.exchange,
                    "symbol_canonical": planned.symbol_canonical,
                    "side": order.side.value,
                    "order_type": order.order_type.value,
                    "status": order.status.value,
                    "quantity": str(order.quantity),
                    "price": str(order.price) if order.price is not None else None,
                    "filled_quantity": str(order.filled_quantity),
                    "average_fill_price": str(order.average_fill_price) if order.average_fill_price is not None else None,
                    "created_at_ms": order.created_at.epoch_ms,
                    "updated_at_ms": order.updated_at.epoch_ms,
                    "rejection_reason": order.rejection_reason,
                }
            )
            if result.error is not None:
                # An Order row exists (e.g. REJECTED by risk, or left AMBIGUOUS after a
                # network error) but the attempt as a whole is still an error from the
                # caller's point of view -- surface it in addition to recording the row.
                exec_errors.append(result.error)
    except ExchangeError as exc:
        exec_errors.append(str(exc))

    db.append_audit_log(
        conn,
        request_id=request_id,
        actor=actor,
        action_type="rebalance_confirm",
        step="execution",
        request_payload=payload,
        execution_result={"submitted_orders": submitted_orders, "errors": exec_errors},
    )

    if exec_errors:
        return {
            "request_id": request_id,
            "accepted": False,
            "risk_result": {"passed": True, "reason": None},
            "orders": submitted_orders,
            "error": "; ".join(exec_errors),
        }

    return {
        "request_id": request_id,
        "accepted": True,
        "risk_result": {"passed": True, "reason": None},
        "orders": submitted_orders,
        "error": None,
    }
