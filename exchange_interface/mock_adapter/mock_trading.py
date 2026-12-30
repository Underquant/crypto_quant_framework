"""Mock trading adapter: implements TradingInterface with fault injection.

Simulates: rate limiting (429), partial fills, timeouts. Real adapters'
own unit tests should mirror these behaviors against their exchange's
actual error codes (mapped through exchange_interface.errors).
"""
from __future__ import annotations

import asyncio
import uuid
from decimal import Decimal

from core.balance import Balance
from core.contract import ContractSpec
from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import Position
from core.symbol import Symbol
from exchange_interface.auth import AuthStrategy, NullAuth
from exchange_interface.errors import (
    ExchangeTimeoutError,
    InvalidSymbolError,
    OrderNotFoundError,
    RateLimitError,
)
from exchange_interface.mock_adapter.mock_state import MockExchangeState
from exchange_interface.trading_interface import TradingInterface


class MockTradingAdapter(TradingInterface):
    """In-memory mock of a trading/account API."""

    def __init__(self, state: MockExchangeState, auth: AuthStrategy | None = None) -> None:
        self._state = state
        self._auth = auth or NullAuth()

    def _maybe_inject_fault(self) -> None:
        cfg = self._state.fault_config
        idx = self._state.next_call_index()
        if cfg.rate_limit_every_n_calls and idx % cfg.rate_limit_every_n_calls == 0:
            raise RateLimitError("mock rate limit exceeded", raw_code=429, retry_after_seconds=1.0)
        if cfg.timeout_every_n_calls and idx % cfg.timeout_every_n_calls == 0:
            raise ExchangeTimeoutError("mock request timed out")

    async def place_order(
        self,
        symbol: Symbol,
        side: OrderSide,
        order_type: OrderType,
        quantity: Decimal,
        *,
        price: Decimal | None = None,
        time_in_force: TimeInForce = TimeInForce.GTC,
        client_order_id: str | None = None,
        reduce_only: bool = False,
    ) -> Order:
        self._maybe_inject_fault()
        if symbol.canonical not in self._state.contracts:
            raise InvalidSymbolError(f"unknown symbol {symbol.canonical}")

        coid = client_order_id or f"mock-{uuid.uuid4().hex[:12]}"
        if coid in self._state.orders:
            # Idempotent resubmission: return the existing order rather than
            # creating a duplicate, mirroring how exchanges dedupe on
            # clientOrderId.
            return self._state.orders[coid]

        order = Order(
            client_order_id=coid,
            symbol=symbol,
            side=side,
            order_type=order_type,
            quantity=quantity,
            price=price,
            time_in_force=time_in_force,
            reduce_only=reduce_only,
            exchange_order_id=self._state.next_exchange_order_id(),
        )

        partial_ratio = self._state.fault_config.partial_fill_ratio
        # MockExchangeState tracks no last/mark price, so a market order without an
        # explicit price has an unknown fill price: report None rather than a fake 0.
        fill_price = price
        if partial_ratio is not None and Decimal("0") < partial_ratio < Decimal("1"):
            # Do NOT quantize to ``quantity``'s exponent: for an integral quantity
            # such as Decimal("1") that rounds 0.5 to 0 (ROUND_HALF_EVEN), i.e. a
            # "partial fill" of zero. Round down to the contract's lot step instead.
            filled_qty = quantity * partial_ratio
            spec = self._state.contracts[symbol.canonical]
            filled_qty = spec.precision.quantity.round_down(filled_qty)
            if filled_qty <= 0 or filled_qty >= quantity:
                raise AssertionError(
                    f"partial_fill_ratio={partial_ratio} yields no valid partial fill for "
                    f"quantity={quantity} with lot step {spec.precision.quantity.step}"
                )
            order.filled_quantity = filled_qty
            order.average_fill_price = fill_price
            order.transition_to(OrderStatus.PARTIALLY_FILLED)
        else:
            order.filled_quantity = quantity
            order.average_fill_price = fill_price
            order.transition_to(OrderStatus.FILLED)

        self._state.orders[coid] = order
        return order

    async def cancel_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        self._maybe_inject_fault()
        order = self._find_order(client_order_id, exchange_order_id)
        if order.is_terminal:
            raise OrderNotFoundError(f"order {order.client_order_id} is already terminal, cannot cancel")
        order.transition_to(OrderStatus.CANCELED)
        return order

    async def get_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        return self._find_order(client_order_id, exchange_order_id)

    def _find_order(self, client_order_id: str | None, exchange_order_id: str | None) -> Order:
        if client_order_id and client_order_id in self._state.orders:
            return self._state.orders[client_order_id]
        if exchange_order_id:
            for order in self._state.orders.values():
                if order.exchange_order_id == exchange_order_id:
                    return order
        raise OrderNotFoundError("order not found for given identifiers")

    async def get_open_orders(self, symbol: Symbol | None = None) -> list[Order]:
        return [
            o
            for o in self._state.orders.values()
            if not o.is_terminal and (symbol is None or o.symbol.canonical == symbol.canonical)
        ]

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        if symbol is not None:
            pos = self._state.positions.get(symbol.canonical)
            return [pos] if pos is not None else []
        return list(self._state.positions.values())

    async def get_balances(self) -> list[Balance]:
        return list(self._state.balances.values())

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        spec = self._state.contracts.get(symbol.canonical)
        if spec is None:
            raise InvalidSymbolError(f"unknown symbol {symbol.canonical}")
        return spec
