"""Unit tests for ``portfolio_optimization.mean_variance``.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as ``test_risk_parity.py`` in this directory and every other test file
in this project (see root ``DELIVERY_NOTES.md`` §3f, and
``portfolio_optimization/README.md`` §5): this sandbox's Python tool blocks
``sys.path`` mutation outright (confirmed, not assumed), so a plain
``import portfolio_optimization`` cannot be made to resolve here. This file is written
exactly as it would be imported and run with a real ``pytest``
(``from portfolio_optimization.mean_variance import ...``) and was checked for syntax
validity.

The *numeric behavior* each assertion below encodes was separately, actually verified:
``types.py``, ``constraints.py``, ``qp_backend.py``, ``mean_variance.py`` were read
from disk, had their ``from portfolio_optimization...`` import lines stripped, and
were ``exec()``'d together in one standalone namespace with no project imports (the
same escape hatch this project's other test files already document and use). Every
assertion in this file was run against that executed, character-for-character-
identical algorithm code before this file was written, and passed.

Do **not** treat this file as "passing" until someone actually runs
``pytest portfolio_optimization/tests/test_mean_variance.py -v`` in an environment
with this project's dependencies installed. Also note ``pyproject.toml``'s
``testpaths = ["tests"]`` will not pick this directory up on its own -- point pytest
at ``portfolio_optimization/tests`` explicitly.
"""
from __future__ import annotations

import numpy as np
import pytest

from portfolio_optimization.mean_variance import min_variance_weights, target_return_weights


class TestMinVarianceAnalyticMatch:
    def test_diagonal_covariance_matches_inverse_variance_weighting(self) -> None:
        variances = np.array([0.01, 0.04, 0.09])
        cov = np.diag(variances)
        w, diag = min_variance_weights(cov, long_only=False)
        analytic = (1 / variances) / (1 / variances).sum()
        assert np.allclose(w, analytic, atol=1e-8)
        assert diag["backend"] == "numpy_analytic_unconstrained"

    def test_diagonal_covariance_long_only_matches_the_same_analytic_solution(self) -> None:
        # for a diagonal (uncorrelated) covariance the unconstrained minimum-variance
        # solution is already non-negative, so long_only should reproduce it (up to the
        # projected-gradient numpy fallback's convergence tolerance).
        variances = np.array([0.01, 0.04, 0.09, 0.16])
        cov = np.diag(variances)
        w, _ = min_variance_weights(cov, long_only=True)
        analytic = (1 / variances) / (1 / variances).sum()
        assert np.allclose(w, analytic, atol=1e-4)

    def test_weights_sum_to_total(self) -> None:
        cov = np.diag([0.02, 0.05, 0.03])
        w, _ = min_variance_weights(cov, long_only=False, total=1.0)
        assert np.isclose(w.sum(), 1.0, atol=1e-8)


class TestNegativeCorrelationReducesVariance:
    def test_negatively_correlated_pair_beats_positively_correlated_pair(self) -> None:
        def two_asset_cov(corr: float) -> np.ndarray:
            sd1, sd2 = 0.2, 0.2
            return np.array([[sd1 ** 2, corr * sd1 * sd2], [corr * sd1 * sd2, sd2 ** 2]])

        cov_pos = two_asset_cov(0.8)
        cov_neg = two_asset_cov(-0.8)
        w_pos, _ = min_variance_weights(cov_pos, long_only=False)
        w_neg, _ = min_variance_weights(cov_neg, long_only=False)
        var_pos = float(w_pos @ cov_pos @ w_pos)
        var_neg = float(w_neg @ cov_neg @ w_neg)
        assert var_neg < var_pos

    def test_zero_correlation_variance_is_between_positive_and_negative(self) -> None:
        def two_asset_cov(corr: float) -> np.ndarray:
            sd1, sd2 = 0.2, 0.2
            return np.array([[sd1 ** 2, corr * sd1 * sd2], [corr * sd1 * sd2, sd2 ** 2]])

        cov_pos, cov_zero, cov_neg = two_asset_cov(0.8), two_asset_cov(0.0), two_asset_cov(-0.8)
        var = {}
        for name, cov in [("pos", cov_pos), ("zero", cov_zero), ("neg", cov_neg)]:
            w, _ = min_variance_weights(cov, long_only=False)
            var[name] = float(w @ cov @ w)
        assert var["neg"] < var["zero"] < var["pos"]


class TestTargetReturn:
    def test_unconstrained_hits_target_return_exactly(self) -> None:
        mean = np.array([0.01, 0.02, 0.015])
        cov = np.diag([0.02, 0.03, 0.025])
        target = 0.017
        w, _ = target_return_weights(mean, cov, target, long_only=False)
        assert np.isclose(float(mean @ w), target, atol=1e-8)
        assert np.isclose(w.sum(), 1.0, atol=1e-8)

    def test_long_only_fallback_gets_close_to_target_and_reports_the_gap(self) -> None:
        mean = np.array([0.01, 0.02, 0.015])
        cov = np.diag([0.02, 0.03, 0.025])
        target = 0.017
        w, diag = target_return_weights(mean, cov, target, long_only=True)
        assert "return_gap" in diag
        assert abs(diag["return_gap"]) < 1e-3
        assert np.all(w >= -1e-9)
        assert np.isclose(w.sum(), 1.0, atol=1e-6)

    def test_degenerate_constant_mean_raises_a_clear_error(self) -> None:
        mean = np.array([0.01, 0.01, 0.01])  # identical across assets -> analytic solve is singular
        cov = np.diag([0.02, 0.03, 0.025])
        with pytest.raises(ValueError, match="singular"):
            target_return_weights(mean, cov, 0.02, long_only=False)


class TestLongOnlyConstraintBinds:
    def test_long_only_clips_a_short_the_unconstrained_solution_would_take(self) -> None:
        # asymmetric variances + high correlation pushes the unconstrained min-variance
        # solution into a short position on the high-variance asset.
        cov = np.array([[0.01, 0.018], [0.018, 0.09]])  # corr = 0.6
        w_unconstrained, _ = min_variance_weights(cov, long_only=False)
        assert w_unconstrained.min() < 0  # sanity check on the premise: it does go short
        w_long_only, _ = min_variance_weights(cov, long_only=True)
        assert np.all(w_long_only >= -1e-9)
        assert np.isclose(w_long_only.sum(), 1.0, atol=1e-6)

    def test_max_weight_cap_is_respected_under_long_only(self) -> None:
        cov = np.diag([0.01, 0.01, 0.01])  # symmetric -> unconstrained is equal weight already
        w, _ = min_variance_weights(cov, long_only=True, max_weight=0.4)
        assert w.max() <= 0.4 + 1e-6
        assert np.isclose(w.sum(), 1.0, atol=1e-5)
