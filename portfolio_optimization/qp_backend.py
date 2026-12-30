"""Optional scipy.optimize backend, with a pure-numpy fallback.

This module centralizes the "try scipy, else numpy" decision so
``mean_variance.py`` and ``max_sharpe.py`` don't duplicate it. See the
README section "Solver backends" for the full story; summary:

* This package was developed and tested in a sandbox where
  ``import scipy`` was **actually attempted and failed**
  (``ModuleNotFoundError: No module named 'scipy'``) — verified, not
  assumed. Every numeric test in ``tests/`` therefore only exercises the
  numpy fallback path below.
* ``scipy.optimize`` (SLSQP) is tried lazily, at call time, in a
  ``try/except ImportError`` — if you run this package in an environment
  that *does* have scipy installed (see the optional
  ``portfolio-optimization-scipy`` extra in this project's
  ``pyproject.toml``), the scipy path activates automatically and no code
  change is needed. That path has **not** been numerically verified in
  this project (no sandbox had scipy available to test against) — if you
  rely on it, re-run ``tests/test_portfolio_optimization.py`` (or your
  own tests) yourself in that environment before trusting it.
* No cvxpy/PyPortfolioOpt/other third-party optimization package is used
  or declared, for the same reason: unavailable in every sandbox this
  package was built/tested in, so no claim can be honestly made about
  them. If you have one of those available and prefer it, the numpy
  fallback functions below are the natural place to swap in a call to it;
  the input/output contract (mean, cov in; weight vector + diagnostics
  dict out) is intentionally the same shape a cvxpy/PyPortfolioOpt-backed
  implementation would need.
"""
from __future__ import annotations

import numpy as np

from portfolio_optimization.constraints import clip_and_renormalize, project_capped_simplex, project_simplex

try:
    import scipy.optimize as _scipy_optimize  # type: ignore

    SCIPY_AVAILABLE = True
except ImportError:
    _scipy_optimize = None
    SCIPY_AVAILABLE = False


# ---------------------------------------------------------------------------
# Minimum-variance QP: minimize 0.5 w'Sigma w  s.t. sum(w) = total [, 0<=w<=cap]
# ---------------------------------------------------------------------------

def solve_min_variance(
    cov: np.ndarray,
    long_only: bool,
    max_weight: float | None,
    total: float,
) -> tuple[np.ndarray, dict]:
    n = cov.shape[0]

    if not long_only:
        # Analytic unconstrained (shorting allowed) solution via Lagrange
        # multiplier on sum(w) = total: w = total * Sigma^-1 1 / (1' Sigma^-1 1).
        ones = np.ones(n)
        inv_cov_ones = np.linalg.solve(cov, ones)
        w = total * inv_cov_ones / (ones @ inv_cov_ones)
        return w, {"backend": "numpy_analytic_unconstrained"}

    if SCIPY_AVAILABLE:
        w0 = np.full(n, total / n)
        bounds = [(0.0, max_weight if max_weight is not None else total) for _ in range(n)]
        cons = [{"type": "eq", "fun": lambda w: w.sum() - total}]
        res = _scipy_optimize.minimize(
            lambda w: 0.5 * w @ cov @ w,
            w0,
            jac=lambda w: cov @ w,
            bounds=bounds,
            constraints=cons,
            method="SLSQP",
            options={"maxiter": 1000, "ftol": 1e-12},
        )
        w = project_simplex(res.x, total=total) if max_weight is None else project_capped_simplex(
            res.x, cap=max_weight, total=total
        )
        return w, {"backend": "scipy_slsqp", "success": bool(res.success), "message": str(res.message)}

    # Numpy fallback: projected gradient descent on the simplex (or capped simplex).
    w, diag = _projected_gradient_min_variance(cov, max_weight, total)
    diag["backend"] = "numpy_projected_gradient"
    return w, diag


def _projected_gradient_min_variance(
    cov: np.ndarray, max_weight: float | None, total: float, max_iter: int = 2000, tol: float = 1e-10
) -> tuple[np.ndarray, dict]:
    n = cov.shape[0]
    w = np.full(n, total / n)
    lipschitz = float(np.linalg.eigvalsh(cov).max())
    step = 1.0 / max(lipschitz, 1e-12)

    def project(v: np.ndarray) -> np.ndarray:
        return project_simplex(v, total=total) if max_weight is None else project_capped_simplex(
            v, cap=max_weight, total=total
        )

    converged = False
    it = 0
    for it in range(1, max_iter + 1):
        grad = cov @ w
        w_new = project(w - step * grad)
        if np.max(np.abs(w_new - w)) < tol:
            w = w_new
            converged = True
            break
        w = w_new
    return w, {"iterations": it, "converged": converged}


# ---------------------------------------------------------------------------
# Target-return QP: minimize 0.5 w'Sigma w s.t. sum(w)=total, mean'w=target
# ---------------------------------------------------------------------------

def solve_target_return(
    mean: np.ndarray,
    cov: np.ndarray,
    target_return: float,
    long_only: bool,
    max_weight: float | None,
    total: float,
) -> tuple[np.ndarray, dict]:
    n = cov.shape[0]

    if not long_only:
        # Analytic two-constraint Lagrangian solution (classic Markowitz
        # closed form): w = Sigma^-1 (lambda1 * 1 + lambda2 * mean),
        # solved for lambda1, lambda2 from the two linear constraints.
        ones = np.ones(n)
        inv_cov_ones = np.linalg.solve(cov, ones)
        inv_cov_mean = np.linalg.solve(cov, mean)
        A = ones @ inv_cov_ones
        B = ones @ inv_cov_mean
        C = mean @ inv_cov_mean
        denom = A * C - B * B
        if abs(denom) < 1e-14:
            raise ValueError(
                "target-return analytic solve is numerically singular (A*C - B^2 ~ 0); "
                "mean vector may be (near-)constant across assets"
            )
        lam1 = (C * total - B * target_return) / denom
        lam2 = (A * target_return - B * total) / denom
        w = lam1 * inv_cov_ones + lam2 * inv_cov_mean
        return w, {"backend": "numpy_analytic_unconstrained"}

    if SCIPY_AVAILABLE:
        w0 = np.full(n, total / n)
        bounds = [(0.0, max_weight if max_weight is not None else total) for _ in range(n)]
        cons = [
            {"type": "eq", "fun": lambda w: w.sum() - total},
            {"type": "eq", "fun": lambda w: mean @ w - target_return},
        ]
        res = _scipy_optimize.minimize(
            lambda w: 0.5 * w @ cov @ w,
            w0,
            jac=lambda w: cov @ w,
            bounds=bounds,
            constraints=cons,
            method="SLSQP",
            options={"maxiter": 1000, "ftol": 1e-12},
        )
        w = res.x
        achieved = float(mean @ w)
        return w, {
            "backend": "scipy_slsqp",
            "success": bool(res.success),
            "message": str(res.message),
            "achieved_return": achieved,
        }

    # Numpy fallback: penalty-method projected gradient descent. Minimizes
    # 0.5 w'Sigma w + 0.5*rho*(mean'w - target)^2 over the (capped) simplex.
    # This is an approximate method: it does NOT exactly satisfy
    # mean'w == target_return (it trades off closeness to the target
    # against variance, controlled by rho) -- it gets arbitrarily close as
    # rho -> infinity but large rho makes the gradient landscape harder to
    # descend within max_iter. Diagnostics report the achieved return so
    # the caller can check how close it got.
    rho = 1e5
    n_ = n
    w = np.full(n_, total / n_)

    def project(v: np.ndarray) -> np.ndarray:
        return project_simplex(v, total=total) if max_weight is None else project_capped_simplex(
            v, cap=max_weight, total=total
        )

    grad_lipschitz = float(np.linalg.eigvalsh(cov).max()) + rho * float(mean @ mean)
    step = 1.0 / max(grad_lipschitz, 1e-8)
    converged = False
    it = 0
    for it in range(1, 5001):
        resid = mean @ w - target_return
        grad = cov @ w + rho * resid * mean
        w_new = project(w - step * grad)
        if np.max(np.abs(w_new - w)) < 1e-11:
            w = w_new
            converged = True
            break
        w = w_new
    achieved = float(mean @ w)
    return w, {
        "backend": "numpy_penalty_projected_gradient",
        "iterations": it,
        "converged": converged,
        "achieved_return": achieved,
        "target_return": target_return,
        "return_gap": achieved - target_return,
    }


# ---------------------------------------------------------------------------
# Max Sharpe: maximize (mean'w - rf) / sqrt(w'Sigma w) s.t. sum(w)=total [, w>=0]
# ---------------------------------------------------------------------------

def solve_max_sharpe(
    mean: np.ndarray,
    cov: np.ndarray,
    risk_free: float,
    long_only: bool,
    max_weight: float | None,
    total: float,
) -> tuple[np.ndarray, dict]:
    n = cov.shape[0]
    excess = mean - risk_free

    if not long_only:
        # Analytic tangency-portfolio formula: w_raw = Sigma^-1 * excess,
        # normalized so sum(w) = total. Valid whenever sum(w_raw) != 0.
        w_raw = np.linalg.solve(cov, excess)
        s = w_raw.sum()
        if abs(s) < 1e-12:
            raise ValueError(
                "max-Sharpe analytic solve is degenerate (sum of unnormalized tangency "
                "weights ~ 0); no well-defined tangency portfolio for this mean/cov/rf"
            )
        w = w_raw * (total / s)
        return w, {"backend": "numpy_analytic_unconstrained"}

    if SCIPY_AVAILABLE:
        w0 = np.full(n, total / n)
        bounds = [(0.0, max_weight if max_weight is not None else total) for _ in range(n)]
        cons = [{"type": "eq", "fun": lambda w: w.sum() - total}]

        def neg_sharpe(w: np.ndarray) -> float:
            port_ret = excess @ w
            port_var = w @ cov @ w
            port_vol = np.sqrt(max(port_var, 1e-18))
            return -port_ret / port_vol

        res = _scipy_optimize.minimize(
            neg_sharpe, w0, bounds=bounds, constraints=cons, method="SLSQP",
            options={"maxiter": 1000, "ftol": 1e-12},
        )
        w = res.x
        return w, {"backend": "scipy_slsqp", "success": bool(res.success), "message": str(res.message)}

    # Numpy fallback heuristic for the long-only case: compute the
    # unconstrained analytic tangency weights, then clip negative weights
    # to zero and renormalize to sum(total) (optionally capping first).
    # This is **not** an exact solution to the long-only Sharpe-maximizing
    # QP -- it is a documented simplification. An exact approach exists
    # (substitute y = w / k, reformulate as a convex QP minimizing
    # y'Sigma y s.t. excess'y = 1, y >= 0, then w = y / sum(y)) but solving
    # that QP without scipy/cvxpy would require hand-rolling another
    # iterative QP solver; given this method already needs expected
    # returns (the dominant source of unreliability here per the README),
    # the extra implementation complexity was not judged worthwhile for a
    # numpy-only fallback path. Use the scipy backend (install the
    # `portfolio-optimization-scipy` extra) for an exact constrained
    # solution.
    w_raw = np.linalg.solve(cov, excess)
    s = w_raw.sum()
    if abs(s) < 1e-12:
        w_unconstrained = np.full(n, total / n)
        degenerate = True
    else:
        w_unconstrained = w_raw * (total / s)
        degenerate = False
    w = clip_and_renormalize(w_unconstrained, total=total, max_weight=max_weight)
    return w, {
        "backend": "numpy_heuristic_clip_renormalize",
        "degenerate_unconstrained_solution": degenerate,
        "note": "long-only result is an approximation; see solve_max_sharpe docstring",
    }
