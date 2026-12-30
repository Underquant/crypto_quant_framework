"""Weight-constraint projections: simplex and capped-simplex.

Used by every solver in this package to enforce "weights sum to
``total``" and, optionally, "no weight exceeds ``max_weight``" (the
extreme-concentration guard rail called for in the README).
"""
from __future__ import annotations

import numpy as np


def project_simplex(v: np.ndarray, total: float = 1.0) -> np.ndarray:
    """Euclidean projection of ``v`` onto ``{x : x >= 0, sum(x) == total}``.

    Standard algorithm (Duchi et al., 2008, "Efficient Projections onto
    the l1-Ball for Learning in High Dimensions", Figure 1 special case
    for the simplex). Pure numpy, O(n log n) via a sort.
    """
    v = np.asarray(v, dtype=float)
    n = v.shape[0]
    if total <= 0:
        raise ValueError(f"total must be > 0, got {total}")
    u = np.sort(v)[::-1]
    css = np.cumsum(u) - total
    idx = np.arange(1, n + 1)
    cond = u - css / idx > 0
    if not np.any(cond):
        # Degenerate (shouldn't happen for finite v, n>=1): fall back to
        # equal weights.
        return np.full(n, total / n)
    rho = idx[cond][-1]
    theta = css[cond][-1] / rho
    return np.maximum(v - theta, 0.0)


def project_capped_simplex(
    v: np.ndarray, cap: float, total: float = 1.0, n_bisect_iter: int = 100
) -> np.ndarray:
    """Euclidean projection of ``v`` onto ``{x : 0 <= x <= cap, sum(x) == total}``.

    Solved by bisection on the single Lagrange multiplier ``tau`` such
    that ``sum(clip(v - tau, 0, cap)) == total`` (monotone decreasing in
    ``tau``, so bisection converges reliably). Requires ``cap * n >=
    total`` (otherwise the feasible set is empty) and ``cap > 0``.
    """
    v = np.asarray(v, dtype=float)
    n = v.shape[0]
    if cap <= 0:
        raise ValueError(f"cap must be > 0, got {cap}")
    if cap * n < total - 1e-12:
        raise ValueError(
            f"infeasible: cap={cap} * n_assets={n} = {cap * n} < total={total}; "
            "raise max_weight or reduce total_weight/add more candidates"
        )

    def f(tau: float) -> float:
        return float(np.clip(v - tau, 0.0, cap).sum() - total)

    lo, hi = float(v.min() - cap), float(v.max())
    f_lo, f_hi = f(lo), f(hi)
    # f is monotone decreasing in tau; ensure bracket is valid.
    tries = 0
    while f_lo < 0 and tries < 50:
        lo -= cap
        f_lo = f(lo)
        tries += 1
    tries = 0
    while f_hi > 0 and tries < 50:
        hi += cap
        f_hi = f(hi)
        tries += 1

    for _ in range(n_bisect_iter):
        mid = 0.5 * (lo + hi)
        if f(mid) > 0:
            lo = mid
        else:
            hi = mid
    tau = 0.5 * (lo + hi)
    return np.clip(v - tau, 0.0, cap)


def clip_and_renormalize(v: np.ndarray, total: float = 1.0, max_weight: float | None = None) -> np.ndarray:
    """Cheap heuristic projection: clip negatives to 0, optionally cap, then rescale to sum(total).

    Not an exact Euclidean projection (unlike :func:`project_capped_simplex`)
    — used only where a method's own docstring says it uses this heuristic
    explicitly (e.g. the long-only max-Sharpe fallback), because the exact
    projection would change the objective being approximated. Documented
    at every call site; do not use this as a generic constraint enforcer.
    """
    w = np.maximum(v, 0.0)
    if max_weight is not None:
        w = np.minimum(w, max_weight)
    s = w.sum()
    if s <= 0:
        n = v.shape[0]
        return np.full(n, total / n)
    return w * (total / s)
