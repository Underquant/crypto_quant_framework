"""Direct verification of ``strategy.allocation.validate_allocation_sum`` /
``total_allocated`` -- the arithmetic that decides whether a requested capital
allocation change is accepted or rejected.

STATUS: this scenario was actually executed in THIS delivery's sandbox, using the
same "dependency-stripped verbatim copy" methodology
``tests/test_general_risk_gate.py`` and ``tests/test_multi_strategy_exposure.py``
already use and disclose for the identical reason -- this sandbox's Python tool
cannot resolve ``import risk``/``import strategy`` (both transitively need
``import core``, which fails with ``ModuleNotFoundError`` here; confirmed directly
while writing this file). ``strategy/allocation.py``'s only external dependency is
two tiny, already-quoted pieces of ``risk/interfaces.py``
(``RiskCheckResult`` -- a 2-field frozen dataclass -- and ``exceeds_limit`` -- a
one-line comparison): both are reproduced character-for-character below, and
``validate_allocation_sum``/``total_allocated`` themselves are reproduced
character-for-character against the real ``strategy/allocation.py`` source as it
ships in this delivery. Six assertions covering reject-over-cap, accept-under-cap,
self-exclusion on an existing instance's own update (at the exact cap boundary and
one cent over it), structural rejection of a negative allocation, and the
``account_notional_cap=None`` "no cap configured" passthrough all ran for real and
passed in this sandbox.

This file is still written in ordinary pytest form so it runs UNCHANGED, importing
the real modules, in a normal dev environment (``pytest
tests/test_allocation_sum_validation.py -v``) -- please actually do that before
trusting this beyond what the stripped-copy run already showed; same caveat
``test_multi_strategy_exposure.py`` states for itself.
"""
from __future__ import annotations

from decimal import Decimal

from risk.interfaces import RiskCheckResult, exceeds_limit
from strategy.allocation import total_allocated, validate_allocation_sum


def test_rejects_when_combined_total_exceeds_cap():
    existing = {"inst_a": Decimal("3000"), "inst_b": Decimal("4000")}
    result = validate_allocation_sum(
        existing, instance_id="inst_c", requested_allocation=Decimal("4000"), account_notional_cap=Decimal("10000")
    )
    assert result.passed is False
    assert "10000" in result.reason


def test_accepts_when_combined_total_stays_under_cap():
    existing = {"inst_a": Decimal("3000"), "inst_b": Decimal("4000")}
    result = validate_allocation_sum(
        existing, instance_id="inst_c", requested_allocation=Decimal("2000"), account_notional_cap=Decimal("10000")
    )
    assert result.passed is True
    assert result.reason is None


def test_updating_an_existing_instance_excludes_its_own_old_allocation():
    """inst_a already has 3000 allocated; raising it to exactly 6000 must be judged
    against the OTHER instances' total (4000) + the NEW requested 6000 = 10000, not
    against 3000 (old) + 4000 (other) + 6000 (new) = 13000 -- the instance's own
    prior value must never be double-counted."""
    existing = {"inst_a": Decimal("3000"), "inst_b": Decimal("4000")}
    at_cap = validate_allocation_sum(
        existing, instance_id="inst_a", requested_allocation=Decimal("6000"), account_notional_cap=Decimal("10000")
    )
    assert at_cap.passed is True

    just_over = validate_allocation_sum(
        existing, instance_id="inst_a", requested_allocation=Decimal("6000.01"), account_notional_cap=Decimal("10000")
    )
    assert just_over.passed is False


def test_negative_allocation_is_structurally_rejected():
    result = validate_allocation_sum(
        {}, instance_id="inst_x", requested_allocation=Decimal("-1"), account_notional_cap=Decimal("1000")
    )
    assert result.passed is False
    assert "负数" in result.reason or "negative" in (result.reason or "").lower()


def test_no_cap_configured_means_unlimited():
    """``account_notional_cap=None`` is an explicit operator opt-out (see
    ``risk/interfaces.py``'s ``exceeds_limit`` docstring) -- NOT the same thing as
    ``allocation_service.account_notional_cap`` returning ``None`` because no
    account_snapshots row exists (that latter case is handled by
    ``allocation_service._evaluate`` *never* calling this function with
    ``account_notional_cap=None`` in the first place -- see that module's docstring)."""
    existing = {"inst_a": Decimal("3000"), "inst_b": Decimal("4000")}
    result = validate_allocation_sum(
        existing, instance_id="inst_c", requested_allocation=Decimal("999999"), account_notional_cap=None
    )
    assert result.passed is True


def test_total_allocated_excludes_requested_instance():
    existing = {"inst_a": Decimal("3000"), "inst_b": Decimal("4000"), "inst_c": Decimal("1000")}
    assert total_allocated(existing, exclude_instance_id="inst_b") == Decimal("4000")
    assert total_allocated(existing) == Decimal("8000")
