"""Unit tests for ``portfolio_optimization.max_sharpe``.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as ``test_risk_parity.py``/``test_mean_variance.py`` in this
directory (see root ``DELIVERY_NOTES.md`` §3f and ``portfolio_optimization/README.md``
§5): this sandbox's Python tool blocks ``sys.path`` mutation outright (confirmed, not
assumed), so a plain ``import portfolio_optimization`` cannot be made to resolve here.
This file is written exactly as it would be imported and run with a real ``pytest``
and was checked for syntax validity.

The *numeric behavior* each assertion below encodes was separately, actually
verified: ``types.py``, ``constraints.py``, ``qp_backend.py``, ``max_sharpe.py`` were
read from disk, had their ``from portfolio_optimization...`` import lines stripped,
and were ``exec()``'d together in one standalone namespace with no project imports
(the same escape hatch this project's other test files already document and use).
Every assertion in this file was run against that executed, character-for-character-
identical algorithm code before this file was written, and passed.

Do **not** treat this file as "passing" until someone actually runs
``pytest portfolio_optimization/tests/test_max_sharpe.py -v`` in an environment with
this project's dependencies installed. Also note ``pyproject.toml``'s
``testpaths = ["tests"]`` will not pick this directory up on its own -- point pytest
at ``portfolio_optimization/tests`` explicitly.
"""
from __future__ import annotations

import numpy as np
import pytest

from portfolio_optimization.max_sharpe import max_sharpe_weights


def _sharpe(w: np.ndarray, mean: np.ndarray, cov: np.ndarray, risk_free: float = 0.0) -> float:
    ret = float(mean @ w) - risk_free
    vol = float(np.sqrt(w @ cov @ w))
    return ret / vol


class TestHigherSharpeAssetGetsMoreWeight:
    def test_higher_expected_return_asset_gets_more_weight_under_equal_variance(self) -> None:
        # equal variance, uncorrelated -> weight ordering should follow expected-return ordering
        mean = np.array([0.02, 0.01, 0.005])
        cov = np.diag([0.04, 0.04, 0.04])
        w, diag = max_sharpe_weights(mean, cov, risk_free=0.0, long_only=False)
        assert w[0] > w[1] > w[2]
        assert diag["backend"] == "numpy_analytic_unconstrained"

    def test_scaling_up_one_assets_return_increases_its_relative_weight(self) -> None:
        cov = np.diag([0.04, 0.04])
        mean_a = np.array([0.01, 0.01])
        mean_b = np.array([0.03, 0.01])  # asset 0's edge over asset 1 widened
        w_a, _ = max_sharpe_weights(mean_a, cov, long_only=False)
        w_b, _ = max_sharpe_weights(mean_b, cov, long_only=False)
        assert w_b[0] / w_b[1] > w_a[0] / w_a[1]


class TestOptimizedSharpeDominates:
    def test_optimized_portfolio_beats_equal_weight_and_every_single_asset(self) -> None:
        mean = np.array([0.02, 0.01, 0.005])
        cov = np.diag([0.04, 0.04, 0.04])
        w, _ = max_sharpe_weights(mean, cov, risk_free=0.0, long_only=False)
        s_opt = _sharpe(w, mean, cov)
        s_equal = _sharpe(np.full(3, 1 / 3), mean, cov)
        s_best_single = max(_sharpe(np.eye(3)[i], mean, cov) for i in range(3))
        assert s_opt >= s_equal - 1e-9
        assert s_opt >= s_best_single - 1e-9

    def test_optimized_dominance_also_holds_with_correlated_assets(self) -> None:
        mean = np.array([0.015, 0.02, 0.01])
        cov = np.array(
            [
                [0.04, 0.01, 0.0],
                [0.01, 0.05, 0.015],
                [0.0, 0.015, 0.03],
            ]
        )
        w, _ = max_sharpe_weights(mean, cov, risk_free=0.0, long_only=False)
        n = len(mean)
        s_opt = _sharpe(w, mean, cov)
        s_equal = _sharpe(np.full(n, 1 / n), mean, cov)
        s_best_single = max(_sharpe(np.eye(n)[i], mean, cov) for i in range(n))
        assert s_opt >= s_equal - 1e-9
        assert s_opt >= s_best_single - 1e-9


class TestLongOnlyNegativeReturnAsset:
    def test_negative_return_asset_weight_goes_to_near_zero_under_long_only(self) -> None:
        # mean chosen so the unconstrained tangency solution is non-degenerate
        # (sum of unnormalized weights != 0) -- see solve_max_sharpe's degenerate-case guard.
        mean = np.array([0.02, 0.015, -0.03])
        cov = np.diag([0.04, 0.04, 0.04])
        w, diag = max_sharpe_weights(mean, cov, risk_free=0.0, long_only=True)
        assert diag.get("degenerate_unconstrained_solution", False) is False
        assert w[2] < 1e-6
        assert np.all(w >= -1e-9)
        assert np.isclose(w.sum(), 1.0, atol=1e-6)

    def test_degenerate_unconstrained_case_falls_back_to_equal_weight_not_garbage(self) -> None:
        # excess/variance sums to exactly zero here (0.5 + 0.25 - 0.75), triggering the
        # documented degenerate-solution fallback rather than a meaningless huge-magnitude result.
        mean = np.array([0.02, 0.01, -0.03])
        cov = np.diag([0.04, 0.04, 0.04])
        w, diag = max_sharpe_weights(mean, cov, risk_free=0.0, long_only=True)
        assert diag["degenerate_unconstrained_solution"] is True
        assert np.allclose(w, np.full(3, 1 / 3), atol=1e-9)

    def test_non_long_only_degenerate_case_raises_instead_of_returning_nonsense(self) -> None:
        mean = np.array([0.02, 0.01, -0.03])
        cov = np.diag([0.04, 0.04, 0.04])
        with pytest.raises(ValueError, match="degenerate"):
            max_sharpe_weights(mean, cov, risk_free=0.0, long_only=False)
