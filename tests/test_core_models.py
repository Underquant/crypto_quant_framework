"""Unit tests for core data models: timestamps, symbols, contracts, order state machine."""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.order import InvalidOrderTransitionError, Order, OrderSide, OrderStatus, OrderType
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp


def test_timestamp_roundtrip_ms() -> None:
    ts = Timestamp.from_ms(1_700_000_000_000)
    assert ts.to_seconds() == pytest.approx(1_700_000_000.0)
    assert Timestamp.from_datetime(ts.to_datetime()) == ts


def test_symbol_canonical_form(spot_symbol: Symbol) -> None:
    assert spot_symbol.canonical == "mock:BTC/USDT:SPOT"


def test_contract_spec_requires_perpetual_details_for_perp(perp_symbol: Symbol) -> None:
    precision = PrecisionSpec(price=PrecisionRule(step=Decimal("0.01")), quantity=PrecisionRule(step=Decimal("0.001")))
    with pytest.raises(ValueError):
        ContractSpec(symbol=perp_symbol, precision=precision, is_active=True, perpetual=None)


def test_contract_spec_rejects_perpetual_details_for_spot(spot_symbol: Symbol) -> None:
    precision = PrecisionSpec(price=PrecisionRule(step=Decimal("0.01")), quantity=PrecisionRule(step=Decimal("0.001")))
    perp_details = PerpetualDetails(
        contract_multiplier=Decimal("1"),
        default_margin_mode=MarginMode.CROSS,
        max_leverage=Decimal("10"),
        funding=FundingSchedule(interval_hours=8),
        maintenance_margin_rate=Decimal("0.01"),
        liquidation_fee_rate=Decimal("0.001"),
    )
    with pytest.raises(ValueError):
        ContractSpec(symbol=spot_symbol, precision=precision, is_active=True, perpetual=perp_details)


def test_order_state_machine_happy_path(spot_symbol: Symbol) -> None:
    order = Order(
        client_order_id="c1", symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1")
    )
    assert order.status == OrderStatus.NEW
    order.transition_to(OrderStatus.PARTIALLY_FILLED)
    order.transition_to(OrderStatus.FILLED)
    assert order.is_terminal


def test_order_state_machine_rejects_illegal_transition(spot_symbol: Symbol) -> None:
    order = Order(
        client_order_id="c2", symbol=spot_symbol, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1")
    )
    order.transition_to(OrderStatus.FILLED)
    with pytest.raises(InvalidOrderTransitionError):
        order.transition_to(OrderStatus.CANCELED)


def test_order_state_machine_rejects_transition_out_of_terminal(spot_symbol: Symbol) -> None:
    order = Order(
        client_order_id="c3", symbol=spot_symbol, side=OrderSide.SELL, order_type=OrderType.MARKET, quantity=Decimal("1")
    )
    order.transition_to(OrderStatus.REJECTED)
    with pytest.raises(InvalidOrderTransitionError):
        order.transition_to(OrderStatus.NEW)
