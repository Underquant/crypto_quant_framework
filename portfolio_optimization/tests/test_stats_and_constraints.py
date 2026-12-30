"""Unit tests for ``portfolio_optimization.stats`` and ``portfolio_optimization.constraints``.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as the other files in this directory (see root
``DELIVERY_NOTES.md`` §3f and ``portfolio_optimization/README.md`` §5): this
sandbox's Python tool blocks ``sys.path`` mutation outright (confirmed, not assumed),
so a plain ``import portfolio_optimization`` cannot be made to resolve here. This
file is written exactly as it would be imported and run with a real ``pytest`` and
was checked for syntax validity.

The *numeric/logical behavior* each assertion below encodes was separately, actually
verified: ``types.py``, ``constraints.py``, ``stats.py`` were read from disk, had
their ``from portfolio_optimization...`` import lines stripped, and were ``exec()``'d
together in one standalone namespace with no project imports (the same escape hatch
this project's other test files already document and use). Every assertion in this
file was run against that executed, character-for-character-identical algorithm code
before this file was written, and passed.

Do **not** treat this file as "passing" until someone actually runs
``pytest portfolio_optimization/tests/test_stats_and_constraints.py -v`` in an
environment with this project's dependencies installed. Also note
``pyproject.toml``'s ``testpaths = ["tests"]`` will not pick this directory up on
its own -- point pytest at ``portfolio_optimization/tests`` explicitly.
"""
from __future__ import annotations

import numpy as np
import pytest

from portfolio_optimization.constraints import (
    clip_and_renormalize,
    project_capped_simplex,
    project_simplex,
)
from portfolio_optimization.stats import (
    InsufficientDataError,
    MIN_OBSERVATIONS_ABSOLUTE,
    RECOMMENDED_OBS_PER_ASSET,
    align_returns,
    validate_sample_size,
)
from portfolio_optimization.types import CandidateSeries


class TestAlignReturnsTruncation:
    def test_longer_series_is_truncated_to_the_most_recent_common_window(self) -> None:
        long_series = CandidateSeries(id="a", returns=[0.01, 0.02, 0.03, 0.04, 0.05])
        short_series = CandidateSeries(id="b", returns=[0.1, 0.2, 0.3])
        aligned = align_returns([long_series, short_series])
        assert aligned.n_obs == 3
        # column 0 (candidate "a") should keep the LAST 3 values, not the first 3.
        assert np.allclose(aligned.matrix[:, 0], [0.03, 0.04, 0.05])
        assert aligned.truncated_from == {"a": 5}

    def test_equal_length_series_truncates_nothing(self) -> None:
        a = CandidateSeries(id="a", returns=[0.01, 0.02, 0.03])
        b = CandidateSeries(id="b", returns=[0.1, 0.2, 0.3])
        aligned = align_returns([a, b])
        assert aligned.n_obs == 3
        assert aligned.truncated_from == {}

    def test_three_candidates_all_truncate_to_the_shortest(self) -> None:
        a = CandidateSeries(id="a", returns=[1, 2, 3, 4, 5, 6])
        b = CandidateSeries(id="b", returns=[10, 20, 30, 40])
        c = CandidateSeries(id="c", returns=[100, 200])
        aligned = align_returns([a, b, c])
        assert aligned.n_obs == 2
        assert set(aligned.truncated_from.keys()) == {"a", "b"}
        assert np.allclose(aligned.matrix[:, 0], [5, 6])
        assert np.allclose(aligned.matrix[:, 1], [30, 40])

    def test_fewer_than_two_candidates_rejected(self) -> None:
        with pytest.raises(ValueError, match="at least 2"):
            align_returns([CandidateSeries(id="a", returns=[0.1, 0.2, 0.3])])

    def test_duplicate_ids_rejected(self) -> None:
        dup = [
            CandidateSeries(id="a", returns=[0.1, 0.2, 0.3]),
            CandidateSeries(id="a", returns=[0.4, 0.5, 0.6]),
        ]
        with pytest.raises(ValueError, match="duplicate"):
            align_returns(dup)

    def test_empty_returns_series_rejected(self) -> None:
        series = [
            CandidateSeries(id="a", returns=[0.1, 0.2]),
            CandidateSeries(id="b", returns=[]),
        ]
        with pytest.raises(ValueError, match="empty"):
            align_returns(series)

    def test_non_finite_values_rejected(self) -> None:
        series = [
            CandidateSeries(id="a", returns=[0.1, 0.2, 0.3]),
            CandidateSeries(id="b", returns=[0.1, float("nan"), 0.3]),
        ]
        with pytest.raises(ValueError, match="NaN|inf"):
            align_returns(series)

    def test_infinite_value_rejected(self) -> None:
        series = [
            CandidateSeries(id="a", returns=[0.1, 0.2, 0.3]),
            CandidateSeries(id="b", returns=[0.1, float("inf"), 0.3]),
        ]
        with pytest.raises(ValueError, match="NaN|inf"):
            align_returns(series)


class TestSampleSizeProtection:
    def test_n_obs_at_or_below_n_assets_is_refused(self) -> None:
        with pytest.raises(InsufficientDataError, match="singular"):
            validate_sample_size(n_obs=3, n_assets=3, warn_list=[])

    def test_n_obs_below_absolute_floor_is_refused(self) -> None:
        assert MIN_OBSERVATIONS_ABSOLUTE > 1  # sanity check on the constant itself
        with pytest.raises(InsufficientDataError, match="floor"):
            validate_sample_size(n_obs=MIN_OBSERVATIONS_ABSOLUTE - 1, n_assets=1, warn_list=[])

    def test_n_obs_below_recommended_multiple_warns_but_does_not_raise(self) -> None:
        warn_list: list[str] = []
        n_assets = 3
        validate_sample_size(n_obs=n_assets * RECOMMENDED_OBS_PER_ASSET - 1, n_assets=n_assets, warn_list=warn_list)
        assert len(warn_list) == 1
        assert "noisy" in warn_list[0]

    def test_n_obs_at_or_above_recommended_multiple_does_not_warn(self) -> None:
        warn_list: list[str] = []
        n_assets = 3
        validate_sample_size(n_obs=n_assets * RECOMMENDED_OBS_PER_ASSET, n_assets=n_assets, warn_list=warn_list)
        assert warn_list == []

    def test_refusal_does_not_mutate_the_warn_list(self) -> None:
        warn_list: list[str] = []
        with pytest.raises(InsufficientDataError):
            validate_sample_size(n_obs=2, n_assets=5, warn_list=warn_list)
        assert warn_list == []


class TestProjectSimplex:
    def test_point_already_on_the_simplex_is_unchanged(self) -> None:
        v = np.array([0.5, 0.3, 0.2])
        assert np.allclose(project_simplex(v, total=1.0), v, atol=1e-9)

    def test_equal_input_projects_to_equal_weights(self) -> None:
        v = np.array([1.0, 1.0, 1.0])
        assert np.allclose(project_simplex(v, total=1.0), np.full(3, 1 / 3), atol=1e-9)

    def test_negative_components_are_clipped_to_zero_and_sum_is_preserved(self) -> None:
        v = np.array([-1.0, 2.0, 0.5])
        p = project_simplex(v, total=1.0)
        assert np.all(p >= -1e-12)
        assert np.isclose(p.sum(), 1.0, atol=1e-9)

    def test_non_positive_total_rejected(self) -> None:
        with pytest.raises(ValueError, match="total"):
            project_simplex(np.array([0.5, 0.5]), total=0.0)

    def test_respects_a_non_default_total(self) -> None:
        v = np.array([1.0, 1.0, 1.0, 1.0])
        p = project_simplex(v, total=4.0)
        assert np.isclose(p.sum(), 4.0, atol=1e-8)


class TestProjectCappedSimplex:
    def test_feasible_cap_produces_a_valid_capped_distribution(self) -> None:
        p = project_capped_simplex(np.array([0.9, 0.05, 0.05]), cap=0.5, total=1.0)
        assert p.max() <= 0.5 + 1e-9
        assert np.isclose(p.sum(), 1.0, atol=1e-8)
        assert np.all(p >= -1e-12)

    def test_cap_exactly_at_the_feasibility_boundary_forces_equal_weights(self) -> None:
        n = 4
        cap = 1.0 / n
        p = project_capped_simplex(np.array([10.0, -5.0, 3.0, 0.0]), cap=cap, total=1.0)
        assert np.allclose(p, np.full(n, cap), atol=1e-6)

    def test_infeasible_cap_raises_clearly(self) -> None:
        with pytest.raises(ValueError, match="infeasible"):
            project_capped_simplex(np.array([0.5, 0.5, 0.5]), cap=0.2, total=1.0)

    def test_non_positive_cap_rejected(self) -> None:
        with pytest.raises(ValueError, match="cap"):
            project_capped_simplex(np.array([0.5, 0.5]), cap=0.0, total=1.0)

    def test_cap_large_enough_to_be_non_binding_matches_plain_simplex_projection(self) -> None:
        v = np.array([0.5, 0.3, 0.2])
        capped = project_capped_simplex(v, cap=10.0, total=1.0)
        plain = project_simplex(v, total=1.0)
        assert np.allclose(capped, plain, atol=1e-6)


class TestClipAndRenormalize:
    def test_negative_components_clipped_and_result_renormalized(self) -> None:
        w = clip_and_renormalize(np.array([-0.2, 0.5, 0.7]), total=1.0)
        assert np.all(w >= 0)
        assert np.isclose(w.sum(), 1.0, atol=1e-9)

    def test_all_negative_input_falls_back_to_equal_weights(self) -> None:
        w = clip_and_renormalize(np.array([-1.0, -2.0, -3.0]), total=1.0)
        assert np.allclose(w, np.full(3, 1 / 3), atol=1e-9)

    def test_max_weight_cap_is_applied_before_renormalizing_not_after(self) -> None:
        # clip_and_renormalize's own docstring is explicit that this is a cheap
        # heuristic, NOT an exact capped-simplex projection: the cap is applied in the
        # clip step, but the subsequent rescale-to-sum(total) can push weights back
        # above the cap. [0.9, 0.05, 0.05] clipped to cap=0.5 -> [0.5, 0.05, 0.05]
        # (sum 0.6), then rescaled by 1/0.6 -> the cap is NOT preserved post-rescale.
        w = clip_and_renormalize(np.array([0.9, 0.05, 0.05]), total=1.0, max_weight=0.5)
        expected = np.array([0.5, 0.05, 0.05])
        expected = expected * (1.0 / expected.sum())
        assert np.allclose(w, expected, atol=1e-9)
        assert w.max() > 0.5  # documents that the cap is not exact after renormalization
        assert np.isclose(w.sum(), 1.0, atol=1e-8)
