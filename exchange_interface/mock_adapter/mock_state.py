"""Shared in-memory state and fault-injection configuration for the mock adapter.

:class:`MockExchangeState` is the single source of truth both
:class:`~exchange_interface.mock_adapter.mock_market_data.MockMarketDataAdapter`
and
:class:`~exchange_interface.mock_adapter.mock_trading.MockTradingAdapter`
read/write, so a test can construct one state object, hand it to both
adapters, and have them behave as "the same exchange".
"""
from __future__ import annotations

import itertools
from dataclasses import dataclass, field
from decimal import Decimal

from core.balance import Balance
from core.contract import ContractSpec
from core.order import Order
from core.position import Position
from core.symbol import Symbol  # noqa: F401  (re-exported for adapter convenience)
from core.timestamp import Timestamp


@dataclass
class FaultInjectionConfig:
    """Toggles for deterministic fault simulation, used by contract tests.

    Each counter-based field fires once every N calls (1 = every call, 0 =
    never) so tests can assert exact behavior instead of relying on
    randomness. Adapters under test against this mock should handle every
    one of these without crashing.
    """

    rate_limit_every_n_calls: int = 0
    """If > 0, every Nth trading call raises RateLimitError instead of executing."""

    timeout_every_n_calls: int = 0
    """If > 0, every Nth call raises ExchangeTimeoutError instead of executing."""

    partial_fill_ratio: Decimal | None = None
    """If set, market/limit orders fill only this fraction immediately, rest stays open."""

    duplicate_message_every_n: int = 0
    """If > 0, every Nth streamed market-data message is re-delivered once (simulated duplicate)."""

    disconnect_after_n_messages: int = 0
    """If > 0, the feed simulates a disconnect + auto-reconnect after N delivered messages."""


@dataclass
class MockExchangeState:
    """Mutable state shared across mock adapters: contracts, orders, balances, positions."""

    contracts: dict[str, ContractSpec] = field(default_factory=dict)
    """Keyed by Symbol.canonical."""

    orders: dict[str, Order] = field(default_factory=dict)
    """Keyed by client_order_id."""

    balances: dict[str, Balance] = field(default_factory=dict)
    """Keyed by asset."""

    positions: dict[str, Position] = field(default_factory=dict)
    """Keyed by Symbol.canonical."""

    fault_config: FaultInjectionConfig = field(default_factory=FaultInjectionConfig)

    _call_counter: itertools.count = field(default_factory=lambda: itertools.count(1))
    _message_counter: itertools.count = field(default_factory=lambda: itertools.count(1))
    _order_id_counter: itertools.count = field(default_factory=lambda: itertools.count(1))

    def register_contract(self, spec: ContractSpec) -> None:
        self.contracts[spec.symbol.canonical] = spec

    def set_balance(self, asset: str, free: Decimal, locked: Decimal = Decimal("0")) -> None:
        self.balances[asset] = Balance(asset=asset, free=free, locked=locked, updated_at=Timestamp.now())

    def set_position(self, position: Position) -> None:
        self.positions[position.symbol.canonical] = position

    def next_call_index(self) -> int:
        return next(self._call_counter)

    def next_message_index(self) -> int:
        return next(self._message_counter)

    def next_exchange_order_id(self) -> str:
        return f"MOCK-{next(self._order_id_counter)}"
