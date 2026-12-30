"""Price / quantity precision model and rounding helpers.

Exchanges express precision either as a decimal-places count or as a
step size (tick size / lot size); some use both inconsistently across
endpoints. This module standardizes on ``Decimal`` step sizes because
that is the lossless, exchange-agnostic representation, and provides
rounding helpers that every adapter and the risk/execution layers should
reuse instead of re-implementing rounding.
"""
from __future__ import annotations

from dataclasses import dataclass
from decimal import ROUND_CEILING, ROUND_DOWN, ROUND_HALF_UP, Decimal


@dataclass(frozen=True, slots=True)
class PrecisionRule:
    """A step-size based precision rule, e.g. tick size or lot size.

    Attributes:
        step: The smallest allowed increment. A value must be an exact
            multiple of ``step`` (within floating error tolerances handled
            via ``Decimal``).
        min_value: Smallest allowed value (inclusive), e.g. min notional
            or min quantity. ``None`` means no explicit minimum.
        max_value: Largest allowed value (inclusive). ``None`` means no
            explicit maximum.
    """

    step: Decimal
    min_value: Decimal | None = None
    max_value: Decimal | None = None

    def round_down(self, value: Decimal) -> Decimal:
        """Round ``value`` down to the nearest multiple of ``step``.

        This is the safe default for order quantity/price submission: it
        never rounds *up* past what the user asked for.
        """
        if self.step == 0:
            return value
        quotient = (value / self.step).to_integral_value(rounding=ROUND_DOWN)
        return quotient * self.step

    def round_up(self, value: Decimal) -> Decimal:
        """Round ``value`` up (towards +infinity) to the nearest multiple of ``step``.

        Use for SELL limit prices so the order never asks for less than requested.
        """
        if self.step == 0:
            return value
        quotient = (value / self.step).to_integral_value(rounding=ROUND_CEILING)
        return quotient * self.step

    def round_half_up(self, value: Decimal) -> Decimal:
        """Round ``value`` to the nearest multiple of ``step`` (ties away from zero)."""
        if self.step == 0:
            return value
        quotient = (value / self.step).to_integral_value(rounding=ROUND_HALF_UP)
        return quotient * self.step

    def is_valid(self, value: Decimal) -> bool:
        """Whether ``value`` satisfies the step size and min/max bounds."""
        if self.min_value is not None and value < self.min_value:
            return False
        if self.max_value is not None and value > self.max_value:
            return False
        if self.step == 0:
            return True
        remainder = value % self.step
        return remainder == 0


@dataclass(frozen=True, slots=True)
class PrecisionSpec:
    """Price and quantity precision for one instrument."""

    price: PrecisionRule
    quantity: PrecisionRule
    min_notional: Decimal | None = None

    def validate_notional(self, price: Decimal, quantity: Decimal) -> bool:
        if self.min_notional is None:
            return True
        return (price * quantity) >= self.min_notional
