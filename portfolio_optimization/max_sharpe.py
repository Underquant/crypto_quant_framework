"""Maximum Sharpe Ratio optimization.

**Mathematical setup**: maximize the portfolio Sharpe ratio

    (mu'w - risk_free) / sqrt(w' Sigma w)

subject to ``sum(w) = total`` [, ``w >= 0``, ``w <= max_weight``].
Unconstrained (shorting allowed), this has the classic closed-form
"tangency portfolio" solution ``w ~ Sigma^-1 (mu - risk_free * 1)``,
rescaled to sum to ``total``. With ``long_only=True`` this package uses
scipy SLSQP when available, else a documented clip-and-renormalize
heuristic on the unconstrained solution (see
``qp_backend.solve_max_sharpe`` docstring for exactly why, and its
limitation).

**Known limitations — read before using**:

1. This method needs **both** ``mu`` and ``Sigma``, so it inherits
   mean-variance's expected-return sensitivity problem (see
   ``mean_variance.py`` module docstring, point 1) *and* is additionally
   a ratio of two noisy-ish quantities, which can make its argmax even
   more unstable in practice than a fixed-target-return mean-variance
   point. Treat its output with at least as much skepticism as
   mean-variance's, not less, despite "maximize risk-adjusted return"
   sounding like a stronger property than it is out-of-sample.
2. A near-zero or negative denominator / degenerate unconstrained
   solution (``sum(w_raw) ~ 0``) is explicitly detected and raises
   ``ValueError`` (non-long-only) or falls back to equal weights with
   ``diagnostics["degenerate_unconstrained_solution"] = True``
   (long-only numpy fallback) rather than returning a meaningless huge-
   magnitude or NaN weight vector.
3. ``risk_free`` must be supplied in the **same period** as the returns
   fed into this package (e.g. a daily risk-free rate if returns are
   daily) — mixing a quoted annualized risk-free rate with daily returns
   without converting it first will silently distort every result.
"""
from __future__ import annotations

import numpy as np

from portfolio_optimization import qp_backend


def max_sharpe_weights(
    mean: np.ndarray,
    cov: np.ndarray,
    risk_free: float = 0.0,
    long_only: bool = True,
    max_weight: float | None = None,
    total: float = 1.0,
) -> tuple[np.ndarray, dict]:
    """Maximum-Sharpe-ratio ("tangency") portfolio weights.

    See module docstring for the long-only approximation caveat and the
    degenerate-solution handling.
    """
    return qp_backend.solve_max_sharpe(
        mean, cov, risk_free=risk_free, long_only=long_only, max_weight=max_weight, total=total
    )
