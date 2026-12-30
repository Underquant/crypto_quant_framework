"""Deterministic tests for the Top30/Top10 CAPM beta-forecast-optimizer pipeline."""
from __future__ import annotations

import math

import pytest

from strategy.top30_capm import run_top30_capm


def _synthetic_market(n_coins: int = 30, n_bars: int = 141, seed: int = 7):
    """Build strictly aligned close series with a known single-factor structure."""
    closes: dict[str, list[float]] = {}
    turnovers: dict[str, float] = {}
    for i in range(n_coins):
        beta = 0.5 + 0.05 * i
        # Deterministic pseudo-returns: common factor + idiosyncratic wave.
        base = 100.0 * (1.0 + i)
        prices = [base]
        for t in range(1, n_bars):
            m_ret = 0.002 * math.sin(t / 3.0)
            idio = (0.0007 if i < 10 else 0.0015) * math.cos(t / 2.0 + i)
            prices.append(prices[-1] * (1.0 + beta * m_ret + idio))
        sym = f"C{i:02d}"
        closes[sym] = prices
        turnovers[sym] = float(1000 - 20 * i)
    return closes, turnovers


def test_index_betas_and_constraints():
    closes, turnovers = _synthetic_market()
    res = run_top30_capm(
        closes, turnovers, top_n=30, index_n=10, timewindow=120,
        max_gross_leverage=0.8, max_single_weight=0.1, net_exposure_target=0.0,
    )
    assert len(res.universe) == 30
    assert len(res.top10) == 10
    assert res.n_obs == 120
    assert len(res.betas) == 30
    # Synthetic betas increase with rank, so the broader Top30 index has higher
    # beta to Top10 than vice versa; the product equals corr^2 <= 1.
    b30_on_10 = res.index_betas["top30_eq_on_top10_eq"]
    b10_on_30 = res.index_betas["top10_eq_on_top30_eq"]
    assert b30_on_10 > 1.0
    assert 0 < b10_on_30 < 1.0
    assert 0 < b30_on_10 * b10_on_30 <= 1.0 + 1e-9
    assert set(res.index_betas) >= {
        "top30_tw_on_top10_tw", "top10_tw_on_top30_tw", "top30_eq_on_top10_tw",
    }
    # Weights respect exposure, single-name cap and dollar neutrality.
    assert res.gross <= 0.8 + 1e-6
    assert max(abs(w) for w in res.weights.values()) <= 0.1 + 1e-6
    assert abs(res.net) < 0.02
    assert math.isclose(res.portfolio_beta, sum(w * r.beta for r in res.betas for s, w in [(r.symbol, res.weights.get(r.symbol, 0.0))]), abs_tol=1e-6)


def test_capm_price_forecast_matches_expected_return():
    closes, turnovers = _synthetic_market()
    res = run_top30_capm(closes, turnovers, timewindow=60, risk_free_rate=0.0437)
    for row in res.betas:
        assert math.isclose(row.expected_return_periodic, 0.0437 / 8760 + row.beta * (res.market_expected_return_annual / 8760 - 0.0437 / 8760), abs_tol=1e-9)
        assert math.isclose(row.predicted_price_1h, row.last_price * (1 + row.expected_return_periodic), rel_tol=1e-9)
        assert math.isclose(row.predicted_price_24h, row.last_price * (1 + row.expected_return_periodic) ** 24, rel_tol=1e-9)
        assert row.pred_low_1h <= row.predicted_price_1h <= row.pred_high_1h


def test_tradable_filter_and_max_sharpe():
    closes, turnovers = _synthetic_market()
    tradable = [s for s in closes if not s.startswith("C2")]
    for method in ("min_variance", "max_sharpe"):
        res = run_top30_capm(closes, turnovers, timewindow=60, method=method, tradable=tradable)
        assert all(not s.startswith("C2") for s in res.weights)
        assert len(res.betas) == 30  # betas/forecasts still cover full Top30


def test_invalid_inputs():
    closes, turnovers = _synthetic_market(n_coins=5, n_bars=20)
    with pytest.raises(ValueError):
        run_top30_capm(closes, turnovers, top_n=30)
    with pytest.raises(ValueError):
        run_top30_capm(closes, turnovers, top_n=5, timewindow=100)
