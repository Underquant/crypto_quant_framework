"""Unit tests for ``portfolio_optimization.black_litterman``.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as the other files in this directory (see root
``DELIVERY_NOTES.md`` §3f and ``portfolio_optimization/README.md`` §5): this
sandbox's Python tool blocks ``sys.path`` mutation outright (confirmed, not assumed),
so a plain ``import portfolio_optimization`` cannot be made to resolve here. This
file is written exactly as it would be imported and run with a real ``pytest`` and
was checked for syntax validity.

The *numeric behavior* each assertion below encodes was separately, actually
verified: ``types.py``, ``constraints.py``, ``qp_backend.py``, ``mean_variance.py``,
``max_sharpe.py``, ``black_litterman.py`` were read from disk, had their
``from portfolio_optimization...`` import lines stripped, and were ``exec()``'d
together in one standalone namespace with no project imports (the same escape hatch
this project's other test files already document and use). Every assertion in this
file was run against that executed, character-for-character-identical algorithm code
before this file was written, and passed.

Do **not** treat this file as "passing" until someone actually runs
``pytest portfolio_optimization/tests/test_black_litterman.py -v`` in an environment
with this project's dependencies installed. Also note ``pyproject.toml``'s
``testpaths = ["tests"]`` will not pick this directory up on its own -- point pytest
at ``portfolio_optimization/tests`` explicitly.
"""
from __future__ import annotations

import numpy as np
import pytest

from portfolio_optimization.black_litterman import (
    black_litterman_posterior,
    black_litterman_weights,
    implied_equilibrium_returns,
)

COV = np.array(
    [
        [0.04, 0.01, 0.005],
        [0.01, 0.03, 0.004],
        [0.005, 0.004, 0.02],
    ]
)
MARKET_WEIGHTS = np.array([0.5, 0.3, 0.2])
RISK_AVERSION = 2.5


class TestNoViewsDegenerateCase:
    def test_no_views_returns_market_weights_rescaled(self) -> None:
        w, diag = black_litterman_weights(COV, MARKET_WEIGHTS, risk_aversion=RISK_AVERSION)
        assert np.allclose(w, MARKET_WEIGHTS / MARKET_WEIGHTS.sum(), atol=1e-9)
        assert diag["views_applied"] == 0

    def test_no_views_mu_bl_equals_the_implied_equilibrium_returns(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        w, diag = black_litterman_weights(COV, MARKET_WEIGHTS, risk_aversion=RISK_AVERSION)
        assert np.allclose(diag["pi"], pi, atol=1e-9)
        assert np.allclose(diag["mu_bl"], pi, atol=1e-9)

    def test_posterior_function_directly_skips_blending_with_no_P_or_Q(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        mu_bl, sigma_bl, diag = black_litterman_posterior(COV, pi, tau=0.05)
        assert np.array_equal(mu_bl, pi)
        assert np.array_equal(sigma_bl, COV)
        assert diag["views_applied"] == 0

    def test_market_weights_wrong_shape_rejected(self) -> None:
        with pytest.raises(ValueError, match="market_weights"):
            black_litterman_weights(COV, np.array([0.5, 0.5]))


class TestBullishViewShiftsPosteriorTowardTheView:
    def test_bullish_view_moves_posterior_above_prior_and_toward_the_view(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        P = np.array([[1.0, 0.0, 0.0]])
        q_value = pi[0] + 0.05  # bullish: above the market-implied prior
        Q = np.array([q_value])
        mu_bl, _, _ = black_litterman_posterior(COV, pi, tau=0.05, P=P, Q=Q, confidences=np.array([0.5]))
        assert mu_bl[0] > pi[0]
        assert mu_bl[0] < q_value  # pulled toward, not all the way to, the view at moderate confidence

    def test_bearish_view_moves_posterior_below_prior(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        P = np.array([[0.0, 1.0, 0.0]])
        q_value = pi[1] - 0.04
        Q = np.array([q_value])
        mu_bl, _, _ = black_litterman_posterior(COV, pi, tau=0.05, P=P, Q=Q, confidences=np.array([0.5]))
        assert mu_bl[1] < pi[1]
        assert mu_bl[1] > q_value

    def test_relative_view_moves_the_spread_toward_the_stated_relative_return(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        P = np.array([[1.0, -1.0, 0.0]])  # asset 0 outperforms asset 1
        q_value = 0.02
        Q = np.array([q_value])
        mu_bl, _, _ = black_litterman_posterior(COV, pi, tau=0.05, P=P, Q=Q, confidences=np.array([0.5]))
        spread_prior = pi[0] - pi[1]
        spread_post = mu_bl[0] - mu_bl[1]
        assert abs(spread_post - q_value) < abs(spread_prior - q_value)


class TestConfidenceControlsMagnitudeOfShift:
    def test_higher_confidence_pulls_closer_to_the_view(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        P = np.array([[1.0, 0.0, 0.0]])
        q_value = pi[0] + 0.05
        Q = np.array([q_value])
        mu_low, _, _ = black_litterman_posterior(COV, pi, tau=0.05, P=P, Q=Q, confidences=np.array([0.1]))
        mu_high, _, _ = black_litterman_posterior(COV, pi, tau=0.05, P=P, Q=Q, confidences=np.array([0.9]))
        gap_low = abs(q_value - mu_low[0])
        gap_high = abs(q_value - mu_high[0])
        assert gap_high < gap_low

    def test_confidence_out_of_range_rejected(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        with pytest.raises(ValueError, match="confidences"):
            black_litterman_posterior(
                COV, pi, tau=0.05, P=np.array([[1.0, 0.0, 0.0]]), Q=np.array([0.1]), confidences=np.array([1.5])
            )

    def test_confidences_default_to_one_when_omitted(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        mu_default, _, diag_default = black_litterman_posterior(
            COV, pi, tau=0.05, P=np.array([[1.0, 0.0, 0.0]]), Q=np.array([pi[0] + 0.05])
        )
        mu_explicit, _, diag_explicit = black_litterman_posterior(
            COV, pi, tau=0.05, P=np.array([[1.0, 0.0, 0.0]]), Q=np.array([pi[0] + 0.05]), confidences=np.array([1.0])
        )
        assert np.allclose(mu_default, mu_explicit, atol=1e-12)


class TestViewValidation:
    def test_P_without_Q_rejected(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        with pytest.raises(ValueError, match="P and Q"):
            black_litterman_posterior(COV, pi, tau=0.05, P=np.array([[1.0, 0.0, 0.0]]))

    def test_Q_without_P_rejected(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        with pytest.raises(ValueError, match="P and Q"):
            black_litterman_posterior(COV, pi, tau=0.05, Q=np.array([0.1]))

    def test_pi_wrong_shape_rejected(self) -> None:
        with pytest.raises(ValueError, match="pi"):
            black_litterman_posterior(COV, np.array([0.1, 0.2]), tau=0.05)

    def test_non_positive_tau_rejected(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        with pytest.raises(ValueError, match="tau"):
            black_litterman_posterior(COV, pi, tau=0.0)


class TestFinalWeightsStep:
    def test_views_feed_into_max_sharpe_by_default_and_sum_to_total(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        w, diag = black_litterman_weights(
            COV,
            MARKET_WEIGHTS,
            risk_aversion=RISK_AVERSION,
            P=np.array([[1.0, 0.0, 0.0]]),
            Q=np.array([pi[0] + 0.03]),
            confidences=np.array([0.5]),
        )
        assert np.isclose(w.sum(), 1.0, atol=1e-5)
        assert "backend" in diag["final_solve"]  # came from max_sharpe_weights' solver diagnostics

    def test_target_return_switches_final_step_to_mean_variance(self) -> None:
        pi = implied_equilibrium_returns(COV, MARKET_WEIGHTS, RISK_AVERSION)
        w, diag = black_litterman_weights(
            COV,
            MARKET_WEIGHTS,
            risk_aversion=RISK_AVERSION,
            P=np.array([[1.0, 0.0, 0.0]]),
            Q=np.array([pi[0] + 0.03]),
            confidences=np.array([0.5]),
            target_return=0.07,
        )
        assert np.isclose(w.sum(), 1.0, atol=1e-5)
        assert "achieved_return" in diag["final_solve"] or "return_gap" in diag["final_solve"]
