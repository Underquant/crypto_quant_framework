"""Execution-layer interfaces.

Responsible for turning strategy output into exchange orders reliably:
idempotent submission (dedup via client_order_id), handling partial
fills, timing out stale orders, and retrying cancels. Concrete retry/
backoff policy, idempotency, risk-gate wiring, and SQLite persistence are
implemented in ``execution/order_executor.py``
(:class:`~execution.order_executor.SqliteOrderExecutor`),
``execution/idempotency.py``, ``execution/risk_gate.py``, and
``execution/storage.py`` respectively -- see ``execution/README.md`` for
the full design and its known limits. These abstract classes only fix the
shape of the contract; every parameter added below is optional, so no
pre-existing subclass is broken by widening the signatures.
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass
from decimal import Decimal

from core.order import Order
from execution.risk_gate import RiskApprovalContext
from exchange_interface.trading_interface import TradingInterface
from strategy.interfaces import OrderIntent


@dataclass(frozen=True, slots=True)
class ExecutionResult:
    intent: OrderIntent
    order: Order | None
    error: str | None = None


class IdempotencyKeyGenerator(ABC):
    """Generates a stable client_order_id for an OrderIntent so retries don't double-submit."""

    @abstractmethod
    def generate(self, intent: OrderIntent, *, decision_id: str | None = None) -> str:
        """Derive a client_order_id for ``intent``.

        ``decision_id`` should be a caller-supplied, stable-per-decision marker -- see
        ``execution.idempotency.DeterministicIdempotencyKeyGenerator`` for exactly why
        this is required for genuine cross-retry/cross-restart idempotency, and what
        happens (no idempotency guarantee at all) when it is omitted.
        """
        raise NotImplementedError


class OrderExecutor(ABC):
    """Submits OrderIntents through a TradingInterface with retry/timeout/idempotency handling."""

    def __init__(self, trading: TradingInterface) -> None:
        self._trading = trading

    @abstractmethod
    async def execute(
        self,
        intent: OrderIntent,
        *,
        decision_id: str | None = None,
        reference_price: Decimal | None = None,
        risk_context: RiskApprovalContext | None = None,
    ) -> ExecutionResult:
        """Submit ``intent``, subject to risk approval, with idempotent, timeout-safe
        retries, partial-fill polling, and persistence of every outcome (success,
        rejection, timeout, or genuinely unknown).

        ``reference_price`` is used only to estimate notional for the risk-approval
        step (see ``execution.risk_gate``); it is never sent to the exchange.

        ``risk_context`` is optional extra account/market context (positions,
        leverage, market-data timestamp, perpetual margin/funding data, ...) forwarded
        verbatim to the configured ``risk_approver`` -- see ``execution.risk_gate
        .RiskApprovalContext`` for exactly what it enables. Omitting it still runs
        risk approval, just with a narrower set of checks able to actually evaluate.
        """
        raise NotImplementedError

    @abstractmethod
    async def cancel_with_retry(self, order: Order, *, max_attempts: int = 3) -> ExecutionResult:
        """Retry cancellation with backoff; treat OrderNotFoundError as already-terminal
        success (query the live order state to confirm which terminal state, then
        return it rather than the stale pre-cancel order)."""
        raise NotImplementedError
