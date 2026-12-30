"""Strategy interface placeholder.

A strategy consumes market data and current position/account state, and
produces either a target position or concrete order intents. The exact
decision logic is out of scope here; this module only fixes the
input/output contract.
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass
from decimal import Decimal

from core.balance import Balance
from core.market_data import Candle, OrderBookSnapshot, Tick
from core.order import OrderSide, OrderType, TimeInForce
from core.position import Position
from core.symbol import Symbol


@dataclass(frozen=True, slots=True)
class MarketSnapshot:
    """The market-data context a strategy sees at decision time."""

    symbol: Symbol
    latest_candle: Candle | None
    latest_tick: Tick | None
    latest_orderbook: OrderBookSnapshot | None


@dataclass(frozen=True, slots=True)
class PortfolioSnapshot:
    """The account-state context a strategy sees at decision time."""

    positions: tuple[Position, ...]
    balances: tuple[Balance, ...]


@dataclass(frozen=True, slots=True)
class OrderIntent:
    """A strategy's desired order, before execution-layer idempotency/sizing logic applies."""

    symbol: Symbol
    side: OrderSide
    order_type: OrderType
    quantity: Decimal
    price: Decimal | None = None
    time_in_force: TimeInForce = TimeInForce.GTC
    reduce_only: bool = False


@dataclass(frozen=True, slots=True)
class StrategyParamSpec:
    """Declares one tunable, editable parameter of a running :class:`Strategy`.

    This is the "parameter schema" the web dashboard (``web_dashboard/``)
    reads to render an editable parameter list without hardcoding any
    strategy's field names. A strategy declares these; the dashboard only
    ever reads/writes parameter *values* through :meth:`Strategy.get_params`
    / :meth:`Strategy.set_params` -- it never edits strategy source code.

    Attributes:
        name: Stable key, matches a key in ``get_params()``/``set_params()``.
        value_type: One of ``"decimal"``, ``"int"``, ``"bool"``, ``"str"``.
            The dashboard uses this only to pick an appropriate input widget
            and to validate/convert submitted values -- it is not a new
            domain model, just a UI/validation hint.
        default: Default value, in the same shape ``value_type`` implies.
        description: Human-readable explanation shown in the UI.
        min_value: Optional inclusive lower bound (numeric types only).
        max_value: Optional inclusive upper bound (numeric types only).
    """

    name: str
    value_type: str
    default: Decimal | int | bool | str
    description: str = ""
    min_value: Decimal | int | None = None
    max_value: Decimal | int | None = None


@dataclass(frozen=True, slots=True)
class TargetPosition:
    """Alternative strategy output: a desired absolute position rather than discrete orders.

    Letting a strategy emit either this or a list of OrderIntent keeps the
    contract flexible for both "target-position" style strategies
    (rebalancers) and "signal/event" style strategies (one-off entries).
    """

    symbol: Symbol
    target_quantity: Decimal
    """Signed quantity: positive = long, negative = short, 0 = flat."""


class Strategy(ABC):
    """Abstract strategy: market + portfolio state in, order intents or target positions out."""

    @abstractmethod
    def on_market_data(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[OrderIntent] | list[TargetPosition]:
        """TODO: implement decision logic in a concrete strategy subclass."""
        raise NotImplementedError

    @abstractmethod
    def get_param_schema(self) -> list[StrategyParamSpec]:
        """Declare this strategy's tunable parameters (name/type/default/bounds).

        Concrete strategies must implement this so any caller -- the web
        dashboard included -- can discover editable parameters without
        hardcoding them. See :class:`StrategyParamSpec`.
        """
        raise NotImplementedError

    @abstractmethod
    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        """Return the strategy's current live parameter values, keyed by name."""
        raise NotImplementedError

    @abstractmethod
    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        """Apply new parameter values (already validated against the schema)."""
        raise NotImplementedError
