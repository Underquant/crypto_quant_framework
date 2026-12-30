"""Property-based tests (hypothesis) for price/quantity precision rounding and validation."""
from __future__ import annotations

from decimal import Decimal

from hypothesis import given
from hypothesis import strategies as st

from core.precision import PrecisionRule

# Keep step sizes realistic (tick-size-like) to avoid pathological Decimal precision blowups.
_steps = st.sampled_from([Decimal("0.01"), Decimal("0.1"), Decimal("1"), Decimal("0.0001"), Decimal("0.5")])
_raw_values = st.decimals(min_value=Decimal("0"), max_value=Decimal("1000000"), places=6, allow_nan=False, allow_infinity=False)


@given(step=_steps, value=_raw_values)
def test_round_down_result_is_valid_multiple_of_step(step: Decimal, value: Decimal) -> None:
    rule = PrecisionRule(step=step)
    rounded = rule.round_down(value)
    assert rule.is_valid(rounded)


@given(step=_steps, value=_raw_values)
def test_round_down_never_exceeds_original_value(step: Decimal, value: Decimal) -> None:
    rule = PrecisionRule(step=step)
    rounded = rule.round_down(value)
    assert rounded <= value


@given(step=_steps, value=_raw_values)
def test_round_down_is_within_one_step_of_original(step: Decimal, value: Decimal) -> None:
    rule = PrecisionRule(step=step)
    rounded = rule.round_down(value)
    assert value - rounded < step


@given(
    step=_steps,
    multiplier=st.integers(min_value=0, max_value=100000),
)
def test_exact_multiples_are_always_valid(step: Decimal, multiplier: int) -> None:
    rule = PrecisionRule(step=step)
    value = step * multiplier
    assert rule.is_valid(value)


@given(step=_steps, multiplier=st.integers(min_value=0, max_value=100000))
def test_exact_multiples_round_down_to_themselves(step: Decimal, multiplier: int) -> None:
    rule = PrecisionRule(step=step)
    value = step * multiplier
    assert rule.round_down(value) == value


def test_min_max_bounds_are_enforced() -> None:
    rule = PrecisionRule(step=Decimal("0.001"), min_value=Decimal("1"), max_value=Decimal("10"))
    assert not rule.is_valid(Decimal("0.5"))
    assert not rule.is_valid(Decimal("10.5"))
    assert rule.is_valid(Decimal("5"))
