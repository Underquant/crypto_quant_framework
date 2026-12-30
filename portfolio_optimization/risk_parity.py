"""Risk Parity (Equal Risk Contribution) solver.

Math: for weights ``w`` (long-only, ``sum(w) = total``) and covariance
``Sigma``, portfolio variance is ``w' Sigma w`` and asset ``i``'s
*marginal* contribution to that variance is ``(Sigma w)_i``; its
contribution to total portfolio *risk* (std dev) is
``RC_i = w_i * (Sigma w)_i / sqrt(w' Sigma w)``. Equal Risk Contribution
seeks ``w`` such that ``RC_i = b_i * sigma_p`` for every ``i``, where
``b_i`` is asset ``i``'s risk *budget* (defaults to ``1/n``, i.e. every
asset contributes equally to total risk — note this is **not** the same
as equal weight unless assets also have identical variance/covariance
structure).

Algorithm: Cyclical Coordinate Descent (CCD), following Griveau-Billion,
Richard & Roncalli (2013), "A Fast Algorithm for Computing High-dimensional
Risk Parity Portfolios". It solves the equivalent convex problem

    minimize_{x > 0}  0.5 * x' Sigma x - sum_i b_i * log(x_i)

whose first-order conditions are exactly the equal-risk-contribution
equations up to an overall positive scale, then normalizes ``x`` to
``sum(x) = total`` at the end. Each coordinate update solves a 1-D
quadratic exactly (no line search, no learning rate):

    x_i <- (-beta_i + sqrt(beta_i^2 + 4*alpha_i*b_i)) / (2*alpha_i)
    alpha_i = Sigma_ii,  beta_i = sum_{j != i} Sigma_ij * x_j

This is a standard, convergence-guaranteed (the objective is strictly
convex and decreases monotonically under cyclical coordinate updates)
pure linear-algebra method — no scipy/cvxpy required.

**Mathematical assumptions / requirements**:
    * ``Sigma`` must be symmetric positive-definite (enforced upstream by
      ``stats.estimate_mean_cov``'s positive-definiteness check).
    * Risk parity by construction only produces **long-only** weights
      (the quadratic root formula requires ``b_i > 0`` and yields
      ``x_i > 0``); there is no "allow shorting" variant exposed here.
    * Does **not** use expected returns at all — only the covariance
      matrix. This is risk parity's main qualitative advantage over
      mean-variance/max-Sharpe: it sidesteps the expected-return
      estimation problem entirely (see README). It also means risk
      parity cannot express a return target or a return-driven tilt —
      it only equalizes risk contribution.
    * Minimum data requirement: same covariance sample-size floor as
      every other method here (see ``stats.MIN_OBSERVATIONS_ABSOLUTE`` /
      ``RECOMMENDED_OBS_PER_ASSET``).
"""
from __future__ import annotations

import numpy as np

from portfolio_optimization.constraints import project_capped_simplex


def risk_parity_weights(
    cov: np.ndarray,
    risk_budgets: np.ndarray | None = None,
    total: float = 1.0,
    max_weight: float | None = None,
    max_iter: int = 500,
    tol: float = 1e-12,
) -> tuple[np.ndarray, dict]:
    """Solve for Equal (or budgeted) Risk Contribution weights via CCD.

    Args:
        cov: (N, N) symmetric positive-definite covariance matrix.
        risk_budgets: Optional (N,) array of positive risk budgets,
            normalized internally to sum to 1 (defaults to equal budgets
            ``1/N`` — standard "risk parity"; unequal budgets give the
            more general "risk budgeting" variant).
        total: Target sum of output weights (default 1.0).
        max_weight: Optional per-asset cap. Applied as a **post-hoc**
            capped-simplex projection after CCD converges — this is an
            approximation, not an exact solution to a constrained
            risk-budgeting problem with caps (an exact solution would
            need to re-derive the budgeting equations under the cap
            constraint, which this module does not do). If any resulting
            weight was materially changed by the cap, that asset's actual
            risk contribution will no longer exactly equal its budget;
            see ``diagnostics["cap_applied"]``.
        max_iter: CCD iteration cap.
        tol: Convergence tolerance on the max absolute change in ``x``
            between iterations.

    Returns:
        ``(weights, diagnostics)`` where ``diagnostics`` has
        ``iterations``, ``converged``, ``risk_contributions`` (post-
        normalization, as fractions of total portfolio risk — should all
        be close to their budgets when ``converged`` and no cap was
        applied), and ``cap_applied``.
    """
    n = cov.shape[0]
    if cov.shape != (n, n):
        raise ValueError(f"cov must be square, got shape {cov.shape}")

    if risk_budgets is None:
        b = np.full(n, 1.0 / n)
    else:
        b = np.asarray(risk_budgets, dtype=float)
        if b.shape != (n,):
            raise ValueError(f"risk_budgets must have shape ({n},), got {b.shape}")
        if np.any(b <= 0):
            raise ValueError("risk_budgets must all be strictly positive")
        b = b / b.sum()

    alpha = np.diag(cov).copy()
    if np.any(alpha <= 0):
        raise ValueError("covariance diagonal (variances) must all be strictly positive")

    # Initialize from inverse-volatility weights (a common, reasonable
    # starting point -- not itself the answer except in the uncorrelated
    # case).
    x = (1.0 / np.sqrt(alpha))
    x = x / x.sum()

    converged = False
    iterations = 0
    for iterations in range(1, max_iter + 1):
        x_prev = x.copy()
        for i in range(n):
            beta_i = cov[i, :] @ x - cov[i, i] * x[i]
            # Solve alpha_i * xi^2 + beta_i * xi - b_i = 0 for the positive root.
            disc = beta_i * beta_i + 4.0 * alpha[i] * b[i]
            x[i] = (-beta_i + np.sqrt(disc)) / (2.0 * alpha[i])
        if np.max(np.abs(x - x_prev)) < tol:
            converged = True
            break

    weights = x / x.sum() * total

    cap_applied = False
    if max_weight is not None and np.any(weights > max_weight + 1e-12):
        weights = project_capped_simplex(weights, cap=max_weight, total=total)
        cap_applied = True

    port_var = float(weights @ cov @ weights)
    sigma_p = np.sqrt(port_var) if port_var > 0 else 0.0
    marginal = cov @ weights
    risk_contrib = (weights * marginal) / sigma_p if sigma_p > 0 else np.zeros(n)
    risk_contrib_frac = risk_contrib / risk_contrib.sum() if risk_contrib.sum() > 0 else risk_contrib

    diagnostics = {
        "iterations": iterations,
        "converged": converged,
        "risk_contributions": risk_contrib_frac,
        "risk_budgets": b,
        "cap_applied": cap_applied,
        "portfolio_variance": port_var,
    }
    return weights, diagnostics
