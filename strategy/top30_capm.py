"""Top30 / Top10 index beta, CAPM price forecast and portfolio optimization.

Pure computation (no exchange SDK, no credentials, no order placement).
Reproduces and improves the universe/market-proxy construction of
``/Users/wen/Code/trae/bybit_demo.ipynb``:

* ``universe`` = top 30 USDT perps by 24h quote turnover (``top_n``);
* ``top10`` = top 10 of that universe by turnover;
* market proxy ``M`` = equal-weight mean of Top10 *returns* (``mean(axis=1)``
  in the notebook), i.e. a continuously rebalanced equal-weight Top10 index;
* Top30 equal-weight index and turnover-weighted variants are also computed
  so index-to-index betas are explicitly available;
* CAPM expected return ``E[r_i] = rf_p + beta_i * (E[r_M] - rf_p)`` in
  periodic (1h) units, converted into a one-period / 24h conditional price
  forecast with a residual-volatility band;
* shrunk covariance + QP optimizer with explicit leverage / concentration /
  net-exposure / turnover controls (the notebook had none).
"""
from __future__ import annotations

from dataclasses import dataclass, field
from math import sqrt
from typing import Mapping, Sequence

import numpy as np

from portfolio_optimization import qp_backend, stats
from portfolio_optimization.types import CandidateSeries

METHODS = ("min_variance", "max_sharpe")


@dataclass(frozen=True, slots=True)
class BetaRow:
    symbol: str
    rank: int
    turnover_24h: float
    beta: float
    alpha_periodic: float
    r2: float
    resid_std: float
    expected_return_periodic: float
    expected_return_annual: float
    last_price: float
    predicted_price_1h: float
    predicted_price_24h: float
    pred_low_1h: float
    pred_high_1h: float


@dataclass(frozen=True, slots=True)
class Top30CapmResult:
    universe: tuple[str, ...]
    top10: tuple[str, ...]
    n_obs: int
    periods_per_year: int
    method: str
    market_expected_return_annual: float
    risk_free_annual: float
    risk_free_periodic: float
    index_betas: dict[str, float] = field(default_factory=dict)
    betas: tuple[BetaRow, ...] = ()
    weights: dict[str, float] = field(default_factory=dict)
    portfolio_beta: float = 0.0
    gross: float = 0.0
    net: float = 0.0
    diagnostics: dict[str, float | str] = field(default_factory=dict)
    warnings: tuple[str, ...] = ()


def _mean(xs: Sequence[float]) -> float:
    return sum(xs) / len(xs) if xs else 0.0


def _var(xs: Sequence[float]) -> float:
    if len(xs) < 2:
        return 0.0
    m = _mean(xs)
    return sum((x - m) ** 2 for x in xs) / (len(xs) - 1)


def _ols_beta(y: Sequence[float], x: Sequence[float]) -> tuple[float, float, float, float]:
    """Return (beta, alpha, r2, residual_std) for y = alpha + beta * x."""
    n = min(len(y), len(x))
    if n < 3:
        return 1.0, 0.0, 0.0, 0.0
    yy, xx = y[-n:], x[-n:]
    vx = _var(xx)
    if vx <= 1e-18:
        return 1.0, 0.0, 0.0, _var(yy) ** 0.5
    my, mx = _mean(yy), _mean(xx)
    cov = sum((a - my) * (b - mx) for a, b in zip(yy, xx)) / (n - 1)
    beta = cov / vx
    alpha = my - beta * mx
    resid = [a - alpha - beta * b for a, b in zip(yy, xx)]
    vy = _var(yy)
    r2 = (cov * cov / (vx * vy)) if vy > 1e-18 else 0.0
    return beta, alpha, min(max(r2, 0.0), 1.0), _var(resid) ** 0.5


def _equal_weight_index(returns: Mapping[str, Sequence[float]], symbols: Sequence[str], n_obs: int) -> list[float]:
    return [
        _mean([returns[s][-n_obs:][t] for s in symbols])
        for t in range(n_obs)
    ]


def _weighted_index(
    returns: Mapping[str, Sequence[float]], symbols: Sequence[str], weights: Mapping[str, float], n_obs: int
) -> list[float]:
    total = sum(max(weights.get(s, 0.0), 0.0) for s in symbols) or 1.0
    w = {s: max(weights.get(s, 0.0), 0.0) / total for s in symbols}
    return [sum(w[s] * returns[s][-n_obs:][t] for s in symbols) for t in range(n_obs)]


def _clip(v: float, lo: float, hi: float) -> float:
    return min(max(v, lo), hi)


def _apply_constraints(
    raw: Mapping[str, float],
    universe: Sequence[str],
    *,
    max_single_weight: float,
    net_target: float,
    gross_target: float,
    weight_cutoff: float,
    damping: float,
    prev: Mapping[str, float] | None,
) -> dict[str, float]:
    cap = max(float(max_single_weight), 0.0)
    n = len(universe)
    w = {s: _clip(float(raw.get(s, 0.0)), -cap, cap) for s in universe}
    for _ in range(3):
        excess = (sum(w.values()) - net_target) / n
        w = {s: _clip(w[s] - excess, -cap, cap) for s in universe}
    if gross_target > 0 and sum(abs(v) for v in w.values()) > 1e-9:
        for _ in range(5):
            scale = gross_target / max(sum(abs(v) for v in w.values()), 1e-12)
            w = {s: _clip(v * scale, -cap, cap) for s, v in w.items()}
            excess = (sum(w.values()) - net_target) / n
            w = {s: _clip(w[s] - excess, -cap, cap) for s in universe}
    if damping > 0 and prev:
        blended = {s: damping * float(prev.get(s, 0.0)) + (1 - damping) * w[s] for s in universe}
        w = _apply_constraints(
            blended,
            universe,
            max_single_weight=cap,
            net_target=net_target,
            gross_target=gross_target,
            weight_cutoff=0.0,
            damping=0.0,
            prev=None,
        )
    # Clean small weights (notebook clean_weights cutoff=0.01), then renormalize
    # to preserve the gross deployment level.
    gross_before = sum(abs(v) for v in w.values())
    w = {s: v for s, v in w.items() if abs(v) >= weight_cutoff}
    gross_after = sum(abs(v) for v in w.values())
    if gross_after > 1e-9 and gross_before > 1e-9:
        scale = min(gross_before / gross_after, gross_target / gross_after if gross_target > 0 else 1e9)
        w = {s: _clip(v * scale, -cap, cap) for s, v in w.items()}
    return {s: round(v, 8) for s, v in w.items() if abs(v) > 1e-6}


def run_top30_capm(
    closes: Mapping[str, Sequence[float]],
    turnovers24h: Mapping[str, float],
    *,
    top_n: int = 30,
    index_n: int = 10,
    timewindow: int = 120,
    periods_per_year: int = 8760,
    risk_free_rate: float = 0.0437,
    method: str = "min_variance",
    max_single_weight: float = 0.10,
    max_gross_leverage: float = 1.0,
    gross_utilization: float = 1.0,
    net_exposure_target: float = 0.0,
    mu_shrinkage: float = 0.0,
    covariance_shrinkage: float | None = None,
    weight_cutoff: float = 0.01,
    weight_damping: float = 0.0,
    prev_weights: Mapping[str, float] | None = None,
    tradable: Sequence[str] | None = None,
) -> Top30CapmResult:
    """Compute index betas, CAPM price forecasts and optimal portfolio weights."""
    if method not in METHODS:
        raise ValueError(f"unknown method {method!r}")
    if len(closes) < max(top_n, index_n):
        raise ValueError(f"need at least {max(top_n, index_n)} symbols; got {len(closes)}")

    ranked = sorted(
        [s for s in closes if s in turnovers24h and float(turnovers24h[s]) > 0],
        key=lambda s: float(turnovers24h[s]),
        reverse=True,
    )[:top_n]
    if len(ranked) < 3:
        raise ValueError("not enough symbols with valid turnover")
    top10 = ranked[: min(index_n, len(ranked))]
    n_ret = timewindow
    if any(len(closes[s]) < n_ret + 1 for s in ranked):
        raise ValueError(f"need at least {n_ret + 1} aligned close prices per symbol")

    returns = {
        s: [closes[s][i] / closes[s][i - 1] - 1.0 for i in range(len(closes[s]) - n_ret, len(closes[s]))]
        for s in ranked
    }
    m_eq = _equal_weight_index(returns, top10, n_ret)
    all_eq = _equal_weight_index(returns, ranked, n_ret)
    m_tw = _weighted_index(returns, top10, {s: turnovers24h[s] for s in top10}, n_ret)
    all_tw = _weighted_index(returns, ranked, {s: turnovers24h[s] for s in ranked}, n_ret)

    b_all_eq_on_top10_eq, *_ = _ols_beta(all_eq, m_eq)
    b_top10_eq_on_all_eq, *_ = _ols_beta(m_eq, all_eq)
    b_all_tw_on_top10_tw, *_ = _ols_beta(all_tw, m_tw)
    b_top10_tw_on_all_tw, *_ = _ols_beta(m_tw, all_tw)
    b_all_eq_on_top10_tw, *_ = _ols_beta(all_eq, m_tw)

    index_betas = {
        "top30_eq_on_top10_eq": b_all_eq_on_top10_eq,
        "top10_eq_on_top30_eq": b_top10_eq_on_all_eq,
        "top30_tw_on_top10_tw": b_all_tw_on_top10_tw,
        "top10_tw_on_top30_tw": b_top10_tw_on_all_tw,
        "top30_eq_on_top10_tw": b_all_eq_on_top10_tw,
    }

    rf_p = float(risk_free_rate) / max(int(periods_per_year), 1)
    m_mean = _mean(m_eq)
    beta_by_symbol: dict[str, float] = {}
    rows: list[BetaRow] = []
    for rank, s in enumerate(ranked, 1):
        beta, alpha, r2, resid_std = _ols_beta(returns[s], m_eq)
        beta_by_symbol[s] = beta
        mu_p = rf_p + beta * (m_mean - rf_p)
        last_px = closes[s][-1]
        pred_1h = last_px * (1.0 + mu_p)
        pred_24h = last_px * (1.0 + mu_p) ** 24 if 1.0 + mu_p > 0 else 0.0
        band = 1.96 * resid_std
        rows.append(
            BetaRow(
                symbol=s,
                rank=rank,
                turnover_24h=float(turnovers24h[s]),
                beta=beta,
                alpha_periodic=alpha,
                r2=r2,
                resid_std=resid_std,
                expected_return_periodic=mu_p,
                expected_return_annual=mu_p * periods_per_year,
                last_price=last_px,
                predicted_price_1h=pred_1h,
                predicted_price_24h=pred_24h,
                pred_low_1h=max(0.0, last_px * (1.0 + mu_p - band)),
                pred_high_1h=last_px * (1.0 + mu_p + band),
            )
        )

    # Index betas and price forecasts use the full Top30 universe (notebook
    # fidelity). Weight optimization is restricted to actually tradable names.
    opt_symbols = [s for s in ranked if tradable is None or s in set(tradable)]
    if len(opt_symbols) < 3:
        raise ValueError(f"only {len(opt_symbols)} tradable symbols in top{top_n}; need >= 3")

    candidates = [CandidateSeries(id=s, returns=returns[s]) for s in opt_symbols]
    warnings: list[str] = []
    aligned = stats.align_returns(candidates)
    _sample_mean, cov, shrinkage = stats.estimate_mean_cov(
        aligned, warnings, shrinkage_intensity=covariance_shrinkage
    )
    mu_vec = np.array([(1.0 - mu_shrinkage) * (rf_p + beta_by_symbol[s] * (m_mean - rf_p)) for s in opt_symbols], dtype=float)
    if method == "max_sharpe":
        w_raw, diag = qp_backend.solve_max_sharpe(mu_vec, cov, risk_free=rf_p, long_only=False, max_weight=None, total=1.0)
    else:
        w_raw, diag = qp_backend.solve_min_variance(cov, long_only=False, max_weight=None, total=1.0)
    if not np.all(np.isfinite(w_raw)):
        raise ValueError("optimizer produced non-finite weights")

    weights = _apply_constraints(
        {s: float(w_raw[i]) for i, s in enumerate(opt_symbols)},
        opt_symbols,
        max_single_weight=max_single_weight,
        net_target=net_exposure_target,
        gross_target=max_gross_leverage * gross_utilization,
        weight_cutoff=weight_cutoff,
        damping=weight_damping,
        prev=prev_weights,
    )
    beta_contrib = {s: weights.get(s, 0.0) * beta_by_symbol[s] for s in opt_symbols}
    return Top30CapmResult(
        universe=tuple(ranked),
        top10=tuple(top10),
        n_obs=n_ret,
        periods_per_year=periods_per_year,
        method=method,
        market_expected_return_annual=m_mean * periods_per_year,
        risk_free_annual=float(risk_free_rate),
        risk_free_periodic=rf_p,
        index_betas=index_betas,
        betas=tuple(rows),
        weights=weights,
        portfolio_beta=sum(beta_contrib.values()),
        gross=sum(abs(v) for v in weights.values()),
        net=sum(weights.values()),
        diagnostics={
            **{k: (float(v) if isinstance(v, (int, float, np.floating)) else str(v)) for k, v in diag.items()},
            "shrinkage_intensity": float(shrinkage),
            "n_obs": aligned.n_obs,
        },
        warnings=tuple(warnings),
    )
