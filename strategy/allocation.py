"""Multi-strategy capital allocation: the pure, framework-independent core.

Why this module exists
-----------------------
Every piece of this project built so far -- ``strategy/interfaces.py``'s ``Strategy``
ABC, ``execution/order_executor.py``, ``risk/general_risk_gate.py``,
``web_dashboard/backend/strategy_registry.py`` -- assumes exactly ONE running
strategy, talking to the WHOLE account's balance. ``strategy_registry.py`` says this
in its own docstring ("Holds the one running strategy instance the dashboard talks
to"), and ``TargetWeightStrategy._estimate_equity`` sizes every target position off
100% of the account's cash + that symbol's position notional -- there is no notion of
"my slice of the account" anywhere.

Running N strategy instances side by side without changing that assumption is not
safe: if two instances each independently size their target position off the FULL
account equity, each believes it owns the whole pie, and their combined intended
exposure is double (or worse) what the account can actually support -- the risk gate
would only catch this *after the fact*, as a rejected order, never as something the
strategies' own position sizing accounted for.

The fix adopted here (see ``strategy/MULTI_STRATEGY_DESIGN.md`` for the full
rationale) is a **fixed notional allocation per strategy instance**: every instance is
given a fixed slice of capital (``notional_allocation``) at registration time, and
every target-position calculation for that instance must be sized against that slice,
never against the account's total equity. This module is the minimal, dependency-free
model for that: a ``StrategyInstance`` record, and the arithmetic (sum validation) a
caller (today: ``web_dashboard/backend/allocation_service.py``) uses before accepting
a new or changed allocation.

This module imports nothing from ``execution``/``web_dashboard``/``storage`` on
purpose -- it is pure dataclasses + Decimal arithmetic, usable from the dashboard, the
backtest engine, and tests alike, exactly like ``risk/interfaces.py`` already keeps its
own core contract free of any particular persistence/transport choice.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal

from risk.interfaces import RiskCheckResult, exceeds_limit


class AllocationError(Exception):
    """Raised for a structurally invalid allocation request (not a risk rejection --
    see :func:`validate_allocation_sum` for the risk-style accept/reject decision)."""


@dataclass(frozen=True, slots=True)
class StrategyInstance:
    """One registered, uniquely-identified strategy instance.

    Binds together everything the rest of the system needs to treat this instance as
    an independent, isolated unit: which strategy class + parameters to run
    (``strategy_name``/``params``), which exchange/symbols it is allowed to trade
    (``exchange``/``symbols``), and -- the point of this module -- how much notional
    capital it has been allocated (``notional_allocation``). ``enabled=False`` means
    "registered but not currently live" (kept instead of deleted, so historical
    orders/trades attributed to it via ``strategy_instance_id`` remain meaningful).
    """

    instance_id: str
    strategy_name: str
    exchange: str
    symbols: tuple[str, ...]
    """Symbol.canonical strings this instance is allowed to target. Not enforced by
    this module itself (it has no order-level context) -- see
    ``risk/general_risk_gate.py``'s ``StrategyAllocationLimitRule`` and
    ``strategy/MULTI_STRATEGY_DESIGN.md`` "known limitations" for exactly what is and
    is not enforced today."""
    notional_allocation: Decimal
    params: dict[str, str] = field(default_factory=dict)
    """Strategy parameter values, string-encoded the same way
    ``web_dashboard/backend/strategy_registry.save_strategy_params`` already stores
    them -- kept as plain strings here so this dataclass has no dependency on any
    strategy's own value types."""
    enabled: bool = True
    created_at_ms: int = 0
    updated_at_ms: int = 0

    def to_row(self) -> dict:
        """JSON/SQLite-friendly representation -- the inverse of :func:`instance_from_row`."""
        return {
            "instance_id": self.instance_id,
            "strategy_name": self.strategy_name,
            "exchange": self.exchange,
            "symbols": list(self.symbols),
            "notional_allocation": str(self.notional_allocation),
            "params": dict(self.params),
            "enabled": self.enabled,
            "created_at_ms": self.created_at_ms,
            "updated_at_ms": self.updated_at_ms,
        }


def instance_from_row(row: dict) -> StrategyInstance:
    return StrategyInstance(
        instance_id=row["instance_id"],
        strategy_name=row["strategy_name"],
        exchange=row["exchange"],
        symbols=tuple(row.get("symbols", [])),
        notional_allocation=Decimal(str(row["notional_allocation"])),
        params={k: str(v) for k, v in (row.get("params") or {}).items()},
        enabled=bool(row.get("enabled", True)),
        created_at_ms=int(row.get("created_at_ms", 0)),
        updated_at_ms=int(row.get("updated_at_ms", 0)),
    )


def total_allocated(
    existing: dict[str, Decimal],
    *,
    exclude_instance_id: str | None = None,
) -> Decimal:
    """Sum of every instance's ``notional_allocation`` in ``existing`` (keyed by
    ``instance_id``), optionally excluding one instance (used when re-validating an
    *update* to that instance's own allocation rather than a brand-new one)."""
    total = Decimal("0")
    for instance_id, amount in existing.items():
        if instance_id == exclude_instance_id:
            continue
        total += amount
    return total


def validate_allocation_sum(
    existing: dict[str, Decimal],
    *,
    instance_id: str,
    requested_allocation: Decimal,
    account_notional_cap: Decimal | None,
) -> RiskCheckResult:
    """Decide whether setting ``instance_id``'s allocation to ``requested_allocation``
    is acceptable, given every other instance's current allocation in ``existing``.

    Design decision -- reject, never silently clip (see
    ``strategy/MULTI_STRATEGY_DESIGN.md`` "资金分配模型" for the full rationale,
    summarized here): if the sum of all instances' allocations would exceed
    ``account_notional_cap``, this returns a failing :class:`RiskCheckResult` with a
    human-readable reason instead of scaling the request down to whatever headroom is
    left. Silently clipping would mean the caller's displayed/confirmed number (what an
    operator explicitly typed and approved through the preview/confirm flow) silently
    diverges from what was actually applied -- exactly the kind of invisible mismatch
    ``web_dashboard/backend/rebalance_service.py``'s own design notes forbid elsewhere
    ("never accepts a caller-supplied order quantity... only ever submits what preview
    computed"). An operator who wants a smaller allocation can always resubmit one.

    ``requested_allocation`` must also be non-negative -- a negative "allocation" has
    no sensible meaning in this model (short exposure is expressed through the
    strategy's own target quantities, not through a negative capital slice).

    ``account_notional_cap=None`` means "no cap configured" and this check always
    passes (consistent with every other limit in this project -- ``None`` is an
    explicit operator opt-out, not a default-permissive fallback for missing data;
    see ``risk/interfaces.py``'s ``exceeds_limit`` docstring).
    """
    if requested_allocation < 0:
        return RiskCheckResult(
            False,
            f"分配校验：策略实例 {instance_id} 请求的名义资金额度 {requested_allocation} 为负数，不是合法的分配。",
        )

    other_total = total_allocated(existing, exclude_instance_id=instance_id)
    new_total = other_total + requested_allocation

    if exceeds_limit(new_total, account_notional_cap):
        return RiskCheckResult(
            False,
            (
                f"分配校验：策略实例 {instance_id} 请求分配 {requested_allocation}，"
                f"加上其他 {len(existing) - (1 if instance_id in existing else 0)} 个已注册实例合计 {other_total}，"
                f"总分配 {new_total} 将超过账户总可用资金上限 {account_notional_cap}。"
                f"拒绝本次分配变更（不做静默裁剪）——请降低本次申请额度，或先减少/停用其他实例的分配。"
            ),
        )
    return RiskCheckResult(True, None)
