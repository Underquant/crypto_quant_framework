"""Unit tests for ``portfolio_optimization.api.optimize_portfolio`` (the unified entry point).

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as the other files in this directory (see root
``DELIVERY_NOTES.md`` §3f and ``portfolio_optimization/README.md`` §5): this
sandbox's Python tool blocks ``sys.path`` mutation outright (confirmed, not assumed),
so a plain ``import portfolio_optimization`` cannot be made to resolve here. This
file is written exactly as it would be imported and run with a real ``pytest``
(``from portfolio_optimization.api import optimize_portfolio, STANDARD_DISCLAIMER``,
``from portfolio_optimization.types import CandidateSeries``) and was checked for
syntax validity.

The *behavior* each assertion below encodes was separately, actually verified: every
module in this package (``types.py``, ``constraints.py``, ``stats.py``,
``risk_parity.py``, ``qp_backend.py``, ``mean_variance.py``, ``max_sharpe.py``,
``black_litterman.py``, ``api.py``) was read from disk, had its
``from portfolio_optimization...`` import lines stripped, and all nine were
``exec()``'d together, in dependency order, into one standalone namespace with no
project imports -- each earlier module's functions additionally wrapped in a tiny
stand-in object exposed under its own module name (e.g. ``qp_backend.solve_min_variance``)
so later modules' ``module.function(...)``-style calls resolve exactly as they do at
real import time. This is the same escape hatch this project's other test files
already document and use, extended to cover this package's intra-package module
references. Every assertion in this file was run against that executed,
character-for-character-identical algorithm code before this file was written, and
passed.

Do **not** treat this file as "passing" until someone actually runs
``pytest portfolio_optimization/tests/test_api_integration.py -v`` in an environment
with this project's dependencies installed. Also note ``pyproject.toml``'s
``testpaths = ["tests"]`` will not pick this directory up on its own -- point pytest
at ``portfolio_optimization/tests`` explicitly.
"""
from __future__ import annotations

import numpy as np
import pytest

from portfolio_optimization.api import STANDARD_DISCLAIMER, optimize_portfolio
from portfolio_optimization.stats import InsufficientDataError
from portfolio_optimization.types import CandidateSeries, OptimizationResult


def _make_candidates(n_assets: int, n_obs: int, seed: int = 0, base_vol: float = 0.02) -> list[CandidateSeries]:
    rng = np.random.default_rng(seed)
    data = rng.normal(0, base_vol, size=(n_obs, n_assets))
    return [CandidateSeries(id=f"c{i}", returns=list(data[:, i])) for i in range(n_assets)]


class TestMethodDispatch:
    @pytest.mark.parametrize(
        "method,extra_kwargs",
        [
            ("risk_parity", {}),
            ("min_variance", {}),
            ("target_return", {"target_return": 0.0005}),
            ("max_sharpe", {}),
            ("black_litterman", {"market_weights": None}),  # filled in below (needs ids)
        ],
    )
    def test_every_method_dispatches_and_returns_a_valid_result(self, method, extra_kwargs) -> None:
        candidates = _make_candidates(4, 200, seed=1)
        if method == "black_litterman":
            extra_kwargs = {"market_weights": {c.id: 0.25 for c in candidates}}
        result = optimize_portfolio(candidates, method=method, **extra_kwargs)
        assert isinstance(result, OptimizationResult)
        assert result.method == method
        assert set(result.weights.keys()) == {c.id for c in candidates}
        assert np.isclose(sum(result.weights.values()), 1.0, atol=1e-5)

    def test_unknown_method_raises(self) -> None:
        candidates = _make_candidates(3, 100, seed=2)
        with pytest.raises(ValueError, match="unknown method"):
            optimize_portfolio(candidates, method="bogus")

    def test_total_weight_is_echoed_and_actually_respected(self) -> None:
        candidates = _make_candidates(3, 100, seed=3)
        result = optimize_portfolio(candidates, method="risk_parity", total_weight=2.0)
        assert result.total_weight == 2.0
        assert np.isclose(sum(result.weights.values()), 2.0, atol=1e-5)


class TestDisclaimerAlwaysAttached:
    @pytest.mark.parametrize("method", ["risk_parity", "min_variance", "max_sharpe"])
    def test_disclaimer_present_and_matches_the_standard_text(self, method: str) -> None:
        candidates = _make_candidates(3, 100, seed=4)
        result = optimize_portfolio(candidates, method=method)
        assert result.disclaimer == STANDARD_DISCLAIMER
        assert len(result.disclaimer) > 0

    def test_disclaimer_present_even_when_warnings_fire(self) -> None:
        # deliberately small sample relative to asset count -> triggers the
        # RECOMMENDED_OBS_PER_ASSET warning path, but the disclaimer must still be there.
        candidates = _make_candidates(3, 12, seed=5)
        result = optimize_portfolio(candidates, method="min_variance")
        assert result.disclaimer == STANDARD_DISCLAIMER
        assert len(result.warnings) >= 1

    def test_disclaimer_present_on_the_black_litterman_no_views_shortcut(self) -> None:
        candidates = _make_candidates(3, 100, seed=6)
        market_weights = {c.id: 1 / 3 for c in candidates}
        result = optimize_portfolio(candidates, method="black_litterman", market_weights=market_weights)
        assert result.disclaimer == STANDARD_DISCLAIMER


class TestInvalidInputHandling:
    def test_fewer_than_two_candidates_raises(self) -> None:
        candidates = _make_candidates(1, 100, seed=7)
        with pytest.raises(ValueError, match="at least 2"):
            optimize_portfolio(candidates, method="risk_parity")

    def test_target_return_without_target_raises(self) -> None:
        candidates = _make_candidates(3, 100, seed=8)
        with pytest.raises(ValueError, match="target_return"):
            optimize_portfolio(candidates, method="target_return")

    def test_black_litterman_without_market_weights_raises(self) -> None:
        candidates = _make_candidates(3, 100, seed=9)
        with pytest.raises(ValueError, match="market_weights"):
            optimize_portfolio(candidates, method="black_litterman")

    def test_black_litterman_market_weights_missing_an_id_raises(self) -> None:
        candidates = _make_candidates(3, 100, seed=10)
        incomplete = {candidates[0].id: 1.0}
        with pytest.raises(ValueError, match="market_weights"):
            optimize_portfolio(candidates, method="black_litterman", market_weights=incomplete)

    def test_risk_budgets_missing_an_id_raises(self) -> None:
        candidates = _make_candidates(3, 100, seed=11)
        incomplete = {candidates[0].id: 0.5}
        with pytest.raises(ValueError, match="risk_budgets"):
            optimize_portfolio(candidates, method="risk_parity", risk_budgets=incomplete)

    def test_too_little_history_raises_insufficient_data_error(self) -> None:
        candidates = [
            CandidateSeries(id="a", returns=[0.01, 0.02, 0.03]),
            CandidateSeries(id="b", returns=[0.01, 0.02, 0.03]),
        ]
        with pytest.raises(InsufficientDataError):
            optimize_portfolio(candidates, method="min_variance")

    def test_ill_conditioned_covariance_is_mitigated_via_shrinkage_not_silently_wrong(self) -> None:
        # two near-duplicate (highly collinear) series -> should trigger automatic
        # shrinkage (reported in diagnostics/warnings) rather than raising or silently
        # returning an unstable result from an ill-conditioned inverse.
        rng = np.random.default_rng(12)
        base = rng.normal(0, 0.02, size=200)
        candidates = [
            CandidateSeries(id="x", returns=list(base)),
            CandidateSeries(id="y", returns=list(base + 1e-14)),
            CandidateSeries(id="z", returns=list(rng.normal(0, 0.02, size=200))),
        ]
        result = optimize_portfolio(candidates, method="min_variance")
        assert result.diagnostics["shrinkage_intensity_used"] > 0
        assert any("shrinkage" in w for w in result.warnings)
        assert np.isclose(sum(result.weights.values()), 1.0, atol=1e-5)

    def test_exact_duplicate_series_is_handled_via_forced_shrinkage(self) -> None:
        rng = np.random.default_rng(13)
        base = rng.normal(0, 0.02, size=200)
        candidates = [
            CandidateSeries(id="x", returns=list(base)),
            CandidateSeries(id="y", returns=list(base)),  # exact duplicate -> singular sample covariance
        ]
        result = optimize_portfolio(candidates, method="min_variance")
        assert result.diagnostics["shrinkage_intensity_used"] >= 0.5


class TestRiskBudgetsDispatch:
    def test_risk_budgets_forwarded_only_to_risk_parity_and_affect_the_result(self) -> None:
        candidates = _make_candidates(3, 100, seed=14)
        budgets = {c.id: b for c, b in zip(candidates, [0.5, 0.3, 0.2])}
        result = optimize_portfolio(candidates, method="risk_parity", risk_budgets=budgets)
        assert np.isclose(sum(result.weights.values()), 1.0, atol=1e-6)
        assert np.allclose(result.diagnostics["risk_budgets"], [0.5, 0.3, 0.2], atol=1e-9)
