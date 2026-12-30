"""Contract specification model — supports both spot and linear perpetual.

Design decision: a single :class:`ContractSpec` dataclass models both
market types to keep one canonical "instrument info" shape across the
framework, but perpetual-only fields (margin mode, contract multiplier,
funding, liquidation) are grouped into an optional
:class:`PerpetualDetails` sub-object that is ``None`` for spot. This
avoids a sprawl of nullable top-level fields and makes
"is this a perpetual" a single ``is not None`` check, while
``mypy``/type checkers can still see the fields are only valid together.
"""
from __future__ import annotations

from dataclasses import dataclass
from decimal import Decimal
from enum import Enum

from core.precision import PrecisionSpec
from core.symbol import MarketType, Symbol


class MarginMode(str, Enum):
    """Margin mode for a perpetual position. Meaningless for spot."""

    CROSS = "CROSS"
    ISOLATED = "ISOLATED"


@dataclass(frozen=True, slots=True)
class FundingSchedule:
    """Describes how/when funding is charged for a perpetual contract."""

    interval_hours: int
    """Hours between funding settlements, e.g. 8 for a classic 3x/day schedule."""

    funding_rate_cap: Decimal | None = None
    """Exchange-enforced cap on the absolute funding rate per interval, if any."""


@dataclass(frozen=True, slots=True)
class PerpetualDetails:
    """Fields that only make sense for a linear perpetual contract."""

    contract_multiplier: Decimal
    """Underlying quantity represented by one contract unit (often 1 for linear USDT-M)."""

    default_margin_mode: MarginMode
    max_leverage: Decimal
    funding: FundingSchedule
    maintenance_margin_rate: Decimal
    """Minimum maintenance margin ratio used in liquidation calculations."""

    liquidation_fee_rate: Decimal
    """Fee rate charged/retained on forced liquidation, as a fraction of position notional."""


@dataclass(frozen=True, slots=True)
class ContractSpec:
    """Full tradable-instrument specification for one symbol on one exchange.

    Attributes:
        symbol: The canonical :class:`Symbol`.
        precision: Price/quantity precision and min-notional rules.
        is_active: Whether the exchange currently allows trading this symbol.
        perpetual: Present only when ``symbol.market_type`` is
            ``LINEAR_PERPETUAL``; ``None`` for spot. Adapters MUST set this
            consistently with ``symbol.market_type`` — the constructor
            enforces that invariant.
    """

    symbol: Symbol
    precision: PrecisionSpec
    is_active: bool
    perpetual: PerpetualDetails | None = None

    def __post_init__(self) -> None:
        is_perp = self.symbol.market_type == MarketType.LINEAR_PERPETUAL
        if is_perp and self.perpetual is None:
            raise ValueError("perpetual details are required for LINEAR_PERPETUAL symbols")
        if not is_perp and self.perpetual is not None:
            raise ValueError("perpetual details must be None for SPOT symbols")
