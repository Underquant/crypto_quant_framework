"""Converts a strategy's TargetPosition output into an OrderIntent the executor can submit."""
from __future__ import annotations

from decimal import Decimal

from core.order import OrderSide, OrderType, TimeInForce
from strategy.interfaces import OrderIntent, TargetPosition


def target_position_to_intent(
    target: TargetPosition,
    *,
    current_quantity: Decimal,
    order_type: OrderType = OrderType.MARKET,
    price: Decimal | None = None,
    time_in_force: TimeInForce = TimeInForce.GTC,
    min_delta_quantity: Decimal = Decimal("0"),
) -> OrderIntent | None:
    """Return the OrderIntent needed to move from ``current_quantity`` to
    ``target.target_quantity``.

    Returns ``None`` if the absolute delta is ``<= min_delta_quantity`` -- mirrors
    ``risk.dashboard_risk_gate.diff_positions_to_orders``'s "dust differences are
    skipped, not rounded up into a forced order" behavior, expressed in quantity rather
    than notional since this helper has no reference price of its own to compute
    notional with.
    """
    delta = target.target_quantity - current_quantity
    if abs(delta) <= min_delta_quantity:
        return None
    side = OrderSide.BUY if delta > 0 else OrderSide.SELL
    return OrderIntent(
        symbol=target.symbol,
        side=side,
        order_type=order_type,
        quantity=abs(delta),
        price=price,
        time_in_force=time_in_force,
        reduce_only=False,
    )
