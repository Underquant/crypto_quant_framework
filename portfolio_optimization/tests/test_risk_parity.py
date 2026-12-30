"""Unit tests for ``portfolio_optimization.risk_parity``.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as every other test file in this project (see root
``DELIVERY_NOTES.md`` §3f and ``execution/README.md``'s "Testing" section, and
``portfolio_optimization/README.md`` §5 "Test coverage -- honest current state"):
this sandbox's Python tool blocks ``sys.path`` mutation outright (confirmed by
actually trying it, not assumed), so a plain ``import portfolio_optimization`` cannot
be made to resolve here even though this package has no external cross-package
dependency problem of its own -- the blocker is generic to this sandbox, not specific
to this package. This file is written exactly as it would be imported and run with a
real ``pytest`` (``from portfolio_optimization.risk_parity import risk_parity_weights``,
etc.) and was checked for syntax validity.

The *numeric behavior* each assertion below encodes was additionally, separately
verified for real: ``types.py``, ``constraints.py``, ``risk_parity.py`` were read from
disk, had their ``from portfolio_optimization...`` import lines stripped (those names
already exist in the shared exec namespace once each module runs in dependency order),
and were ``exec()``'d together in one standalone namespace with no project imports --
the same "strip cross-package imports, exec the real source" escape hatch this
project's other test files already document and use. Every assertion in this file was
run against that executed, character-for-character-identical algorithm code before
this file was written, and passed. See the session's tool-call history for those runs.

Do **not** treat this file as "passing" until someone actually runs
``pytest portfolio_optimization/tests/test_risk_parity.py -v`` in an environment with
this project's dependencies installed. Note also that this project's ``pyproject.toml``
``[tool.pytest.ini_options]`` sets ``testpaths = ["tests"]`` (the top-level dir) --
running plain ``pytest`` from the repo root will **not** discover this file by itself;
point pytest at ``portfolio_optimization/tests`` explicitly (or add it to
``testpaths``, which is outside this package and was not changed here).
"""
from __future__ import annotations

import numpy as np
import pytest

from portfolio_optimization.risk_parity import risk_parity_weights


class TestEqualRiskContributionBasics:
    def test_two_uncorrelated_equal_variance_assets_get_equal_weight(self) -> None:
        cov = np.array([[0.04, 0.0], [0.0, 0.04]])
        w, diag = risk_parity_weights(cov)
        assert np.allclose(w, [0.5, 0.5], atol=1e-6)
        assert diag["converged"] is True

    def test_three_uncorrelated_equal_variance_assets_get_equal_weight(self) -> None:
        cov = np.diag([0.02, 0.02, 0.02])
        w, diag = risk_parity_weights(cov)
        assert np.allclose(w, np.full(3, 1 / 3), atol=1e-6)

    def test_higher_variance_asset_gets_lower_weight(self) -> None:
        cov = np.array([[0.09, 0.0], [0.0, 0.01]])  # asset 0 has 3x the std dev of asset 1
        w, diag = risk_parity_weights(cov)
        assert w[0] < w[1]
        # uncorrelated case has the well-known closed form w_i ~ 1/sigma_i
        assert np.allclose(w, [0.25, 0.75], atol=1e-6)

    def test_weights_sum_to_total(self) -> None:
        cov = np.array(
            [
                [0.05, 0.01, -0.005],
                [0.01, 0.03, 0.002],
                [-0.005, 0.002, 0.02],
            ]
        )
        w, _ = risk_parity_weights(cov, total=1.0)
        assert np.isclose(w.sum(), 1.0, atol=1e-8)

    def test_weights_sum_to_a_non_default_total(self) -> None:
        cov = np.diag([0.02, 0.03])
        w, _ = risk_parity_weights(cov, total=2.5)
        assert np.isclose(w.sum(), 2.5, atol=1e-8)

    def test_converged_risk_contributions_match_equal_budgets(self) -> None:
        cov = np.array(
            [
                [0.06, 0.02, 0.01],
                [0.02, 0.04, 0.015],
                [0.01, 0.015, 0.03],
            ]
        )
        w, diag = risk_parity_weights(cov)
        assert diag["converged"] is True
        # every asset's realized risk contribution fraction should be ~1/3
        assert np.allclose(diag["risk_contributions"], np.full(3, 1 / 3), atol=1e-4)


class TestUnequalRiskBudgets:
    def test_higher_budget_asset_gets_more_weight(self) -> None:
        cov = np.diag([0.02, 0.02, 0.02])  # identical variances -> budget alone drives weight
        budgets = np.array([0.6, 0.2, 0.2])
        w, diag = risk_parity_weights(cov, risk_budgets=budgets)
        assert w[0] > w[1]
        assert w[0] > w[2]
        assert np.allclose(diag["risk_contributions"], budgets, atol=1e-4)

    def test_risk_budgets_are_normalized_internally(self) -> None:
        cov = np.diag([0.02, 0.02])
        w_a, _ = risk_parity_weights(cov, risk_budgets=np.array([1.0, 1.0]))
        w_b, _ = risk_parity_weights(cov, risk_budgets=np.array([3.0, 3.0]))  # same ratio, different scale
        assert np.allclose(w_a, w_b, atol=1e-8)

    def test_non_positive_budget_rejected(self) -> None:
        cov = np.diag([0.02, 0.02])
        with pytest.raises(ValueError):
            risk_parity_weights(cov, risk_budgets=np.array([1.0, 0.0]))

    def test_wrong_shape_budget_rejected(self) -> None:
        cov = np.diag([0.02, 0.02, 0.02])
        with pytest.raises(ValueError):
            risk_parity_weights(cov, risk_budgets=np.array([1.0, 1.0]))


class TestMaxWeightConstraint:
    def test_cap_feasible_boundary_is_applied_and_respected(self) -> None:
        cov = np.array([[0.04, 0.0], [0.0, 0.04]])  # unconstrained solution is [0.5, 0.5]
        w, diag = risk_parity_weights(cov, max_weight=0.6)
        assert w.max() <= 0.6 + 1e-9
        assert np.isclose(w.sum(), 1.0, atol=1e-8)
        # cap of 0.6 does not bind on an equal-weight [0.5, 0.5] solution
        assert diag["cap_applied"] is False

    def test_cap_that_actually_binds_is_flagged_and_enforced(self) -> None:
        cov = np.array([[0.09, 0.0], [0.0, 0.01]])  # unconstrained solution is [0.25, 0.75]
        w, diag = risk_parity_weights(cov, max_weight=0.6)
        assert w.max() <= 0.6 + 1e-9
        assert np.isclose(w.sum(), 1.0, atol=1e-8)
        assert diag["cap_applied"] is True

    def test_infeasible_cap_raises_a_clear_error_not_a_bad_result(self) -> None:
        cov = np.array([[0.04, 0.0], [0.0, 0.04]])
        # cap=0.3 * n_assets=2 = 0.6 < total=1.0 -> mathematically impossible to satisfy
        with pytest.raises(ValueError, match="infeasible"):
            risk_parity_weights(cov, max_weight=0.3)

    def test_infeasible_cap_message_names_the_remedy(self) -> None:
        cov = np.diag([0.02, 0.02, 0.02, 0.02])
        with pytest.raises(ValueError, match="max_weight|total_weight|candidates"):
            risk_parity_weights(cov, max_weight=0.1)  # 0.1*4=0.4 < 1.0

    def test_cap_exactly_at_the_feasibility_boundary_still_resolves(self) -> None:
        cov = np.diag([0.02, 0.02, 0.02, 0.02])
        cap = 1.0 / 4  # cap * n == total exactly -> only feasible point is equal weight
        w, _ = risk_parity_weights(cov, max_weight=cap)
        assert np.allclose(w, np.full(4, cap), atol=1e-6)


class TestInputValidation:
    def test_non_square_covariance_rejected(self) -> None:
        with pytest.raises(ValueError):
            risk_parity_weights(np.ones((2, 3)))

    def test_non_positive_variance_rejected(self) -> None:
        cov = np.array([[0.0, 0.0], [0.0, 0.02]])
        with pytest.raises(ValueError):
            risk_parity_weights(cov)
