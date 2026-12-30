"""Black-Litterman: blend market-implied equilibrium returns with subjective views.

**Mathematical setup** (He & Litterman (1999) formulation):

1. **Reverse optimization** recovers the *implied equilibrium* excess
   returns ``Pi`` consistent with a reference portfolio ``w_mkt`` under
   mean-variance theory: if ``w_mkt`` were the solution to an
   unconstrained max-Sharpe-style problem with risk-aversion ``delta``,
   then

       Pi = delta * Sigma @ w_mkt

   This is the exact inverse of the analytic unconstrained mean-variance
   first-order condition — "what returns would have to be true for this
   reference portfolio to be mean-variance optimal", rather than
   estimating returns directly from a noisy historical sample mean. This
   is Black-Litterman's central idea and its biggest advantage over
   plain mean-variance (point 1 in ``mean_variance.py``'s docstring).

2. **Views** are optional linear statements about returns: a ``(K, N)``
   pick matrix ``P`` (row ``k`` has ``+1``/weights for the asset(s)
   referenced by view ``k``, 0 elsewhere), a ``(K,)`` vector ``Q`` of the
   view's expected return, and a ``(K,)`` vector of ``confidences`` in
   ``(0, 1]`` (higher = more confident) that set the diagonal view
   uncertainty matrix ``Omega``.

3. **Posterior ("blended") expected returns**:

       M      = inv( inv(tau*Sigma) + P' @ inv(Omega) @ P )
       mu_bl  = M @ ( inv(tau*Sigma) @ Pi + P' @ inv(Omega) @ Q )
       Sigma_bl = Sigma + M        (posterior covariance used downstream)

   ``tau`` is a small scalar (commonly 0.01-0.05) controlling how much
   weight the *prior* (``Pi``) itself gets relative to its own
   uncertainty — it is **not** the asset covariance scale, it only scales
   how uncertain the prior mean estimate ``Pi`` is assumed to be.

4. With no views, this module skips steps 2-3 entirely and returns
   ``w_mkt`` itself as the result (see "Degenerate case" below) rather
   than Pi re-run through a solver, which is mathematically the same
   answer under the exact reverse-optimization identity above but avoids
   compounding floating-point/solver error for no reason.

5. With views, the posterior ``(mu_bl, Sigma_bl)`` is handed to
   ``mean_variance.target_return_weights`` (if ``target_return`` given)
   or ``max_sharpe.max_sharpe_weights`` (default) to produce final
   weights — Black-Litterman is a *returns-estimation* step, not a
   standalone weight solver; it always composes with one of the other
   two methods' QPs for the final allocation.

**View uncertainty (Omega) convention used here** — a simplified, common
convention (not the only one in the literature; Idzorek's 2005 method
using a direct "confidence -> resulting weight tilt" calibration is a
well-known alternative this module does **not** implement):

    Omega_kk = (P_k @ (tau * Sigma) @ P_k') / confidence_k

Lower confidence -> larger Omega_kk -> the view is trusted less and
pulled less far from the prior. ``confidence_k = 1`` sets ``Omega_kk`` to
exactly the prior's own uncertainty scale for that view's exposure
(a "default/moderate confidence" reference point, not "certain").

**Known limitations — read before using, these are in addition to
everything in ``mean_variance.py``'s and ``max_sharpe.py``'s own
"Known limitations" sections, since this module ultimately hands its
output to one of those**:

1. **Black-Litterman is more dependent on subjective judgment than plain
   mean-variance, not less.** It is sometimes mis-described as "fixing"
   mean-variance's instability, but what it actually does is *replace* an
   unreliable statistical estimate (the historical sample mean) with a
   different combination of inputs that are just as capable of being
   wrong: the reference-portfolio weights (which determine ``Pi``), the
   risk-aversion scalar ``delta``, ``tau``, and — most importantly — the
   views (``P``, ``Q``) and confidences themselves, all of which are
   supplied by a human (or another model) and are additional, independent
   sources of assumption/error layered on top of the covariance
   estimation problem that every method in this package already has. A
   bad view with high confidence can bias the result further from
   reasonable than a plain historical-mean mean-variance run would have.
2. **The reverse-optimization step's validity depends entirely on what
   "the market portfolio" (``w_mkt``) means for your candidate set**, and
   for this package's two target use cases that reference is genuinely
   ambiguous:
   * For a universe of **crypto trading pairs**, true float-adjusted
     market-cap weights are a defensible (if still imperfect close to
     a textbook "market portfolio") choice if you have that data; this
     module does **not** fetch market caps for you — you must supply
     ``market_weights`` yourself.
   * For a universe of **strategy instances**, there usually is no
     analogous "market portfolio" at all — it is an internal allocation
     decision, not a traded, float-weighted asset class. Common
     substitutes (current/previous capital allocation, equal weight,
     trailing-AUM) are all defensible-but-arbitrary choices with no
     theoretical backing the way a market-cap-weighted index has for
     public equities. This module defaults ``market_weights`` to equal
     weights **only** as a documented, neutral fallback when the caller
     passes none — it is explicitly not a claim that equal weight *is*
     the right reference portfolio for your strategy allocation; supply
     a deliberately-chosen ``market_weights`` whenever you have one.
3. The posterior covariance addition ``Sigma + M`` is the textbook
   convention used here, but some practitioner implementations omit it
   (using plain ``Sigma`` downstream) — if you need to match a specific
   external Black-Litterman implementation's numbers exactly, check which
   convention it uses.
4. Minimum data requirements are inherited from whatever
   ``Sigma``/covariance estimate you pass in (see ``stats.py``); this
   module performs no additional sample-size validation of its own
   beyond shape checks.
"""
from __future__ import annotations

import numpy as np

from portfolio_optimization import mean_variance, max_sharpe


def implied_equilibrium_returns(cov: np.ndarray, market_weights: np.ndarray, risk_aversion: float) -> np.ndarray:
    """Reverse-optimization step: Pi = risk_aversion * Sigma @ market_weights."""
    return risk_aversion * (cov @ market_weights)


def estimate_risk_aversion(mean_market_excess_return: float, market_variance: float) -> float:
    """Common heuristic: delta = (market excess return) / (market variance).

    This is the textbook CAPM-consistent calibration of the risk-aversion
    scalar (e.g. using a benchmark's own historical excess return and
    variance). It is itself an estimate from noisy historical data (same
    caveat as everywhere else in this package) — a fixed, commonly cited
    default like ``2.5`` is a reasonable alternative when you do not trust
    a from-data estimate of ``delta`` any more than a round-number prior.
    """
    if market_variance <= 0:
        raise ValueError("market_variance must be > 0")
    return mean_market_excess_return / market_variance


def black_litterman_posterior(
    cov: np.ndarray,
    pi: np.ndarray,
    tau: float = 0.05,
    P: np.ndarray | None = None,
    Q: np.ndarray | None = None,
    confidences: np.ndarray | None = None,
) -> tuple[np.ndarray, np.ndarray, dict]:
    """Blend implied equilibrium returns ``pi`` with optional views.

    Args:
        cov: (N, N) covariance matrix.
        pi: (N,) implied equilibrium excess returns (see
            ``implied_equilibrium_returns``).
        tau: Prior-uncertainty scalar (see module docstring point 3).
        P: Optional (K, N) view pick matrix. ``None``/omitted together
            with ``Q`` means "no views" (see ``black_litterman_weights``
            for the no-views shortcut).
        Q: Optional (K,) view return vector.
        confidences: Optional (K,) confidences in ``(0, 1]``; defaults to
            all ``1.0`` (see module docstring's Omega convention) when
            views are given but confidences are not.

    Returns:
        ``(mu_bl, sigma_bl, diagnostics)``.
    """
    n = cov.shape[0]
    if pi.shape != (n,):
        raise ValueError(f"pi must have shape ({n},), got {pi.shape}")
    if tau <= 0:
        raise ValueError("tau must be > 0")

    if P is None and Q is None:
        return pi, cov, {"views_applied": 0}

    if P is None or Q is None:
        raise ValueError("P and Q must be provided together")
    P = np.asarray(P, dtype=float)
    Q = np.asarray(Q, dtype=float)
    k = P.shape[0]
    if P.shape[1] != n:
        raise ValueError(f"P must have shape (K, {n}), got {P.shape}")
    if Q.shape != (k,):
        raise ValueError(f"Q must have shape ({k},), got {Q.shape}")

    if confidences is None:
        confidences = np.ones(k)
    else:
        confidences = np.asarray(confidences, dtype=float)
        if confidences.shape != (k,):
            raise ValueError(f"confidences must have shape ({k},), got {confidences.shape}")
        if np.any(confidences <= 0) or np.any(confidences > 1):
            raise ValueError("confidences must all be in (0, 1]")

    tau_sigma = tau * cov
    omega_diag = np.array(
        [(P[i] @ tau_sigma @ P[i]) / confidences[i] for i in range(k)]
    )
    if np.any(omega_diag <= 0):
        raise ValueError(
            "a view's implied Omega_kk is <= 0 -- check that P's rows are not all-zero"
        )
    omega = np.diag(omega_diag)

    inv_tau_sigma = np.linalg.inv(tau_sigma)
    inv_omega = np.linalg.inv(omega)

    M_inv = inv_tau_sigma + P.T @ inv_omega @ P
    M = np.linalg.inv(M_inv)
    mu_bl = M @ (inv_tau_sigma @ pi + P.T @ inv_omega @ Q)
    sigma_bl = cov + M

    return mu_bl, sigma_bl, {
        "views_applied": k,
        "tau": tau,
        "omega_diagonal": omega_diag,
    }


def black_litterman_weights(
    cov: np.ndarray,
    market_weights: np.ndarray,
    risk_aversion: float = 2.5,
    tau: float = 0.05,
    P: np.ndarray | None = None,
    Q: np.ndarray | None = None,
    confidences: np.ndarray | None = None,
    target_return: float | None = None,
    risk_free: float = 0.0,
    long_only: bool = True,
    max_weight: float | None = None,
    total: float = 1.0,
) -> tuple[np.ndarray, dict]:
    """Full Black-Litterman pipeline: implied returns -> posterior -> final weights.

    Args:
        market_weights: (N,) reference-portfolio weights for reverse
            optimization (see module docstring point 2 — supply a
            deliberately-chosen value; this function does not default it
            for you, unlike ``api.optimize_portfolio`` which falls back
            to equal weights with a warning when the caller passes none).
        risk_aversion: ``delta`` in the reverse-optimization formula (see
            ``estimate_risk_aversion`` for one way to derive it; a fixed
            default of 2.5 is a common textbook value otherwise).
        P, Q, confidences: Optional views — see ``black_litterman_posterior``.
            Omitting both ``P`` and ``Q`` degenerates to returning
            ``market_weights`` directly (the reverse-optimization
            identity guarantees this is what re-solving with ``pi`` would
            give back anyway, up to solver numerical error — see module
            docstring point 4).
        target_return: If given, the final step is
            ``mean_variance.target_return_weights`` aiming for this
            return under the *posterior* ``mu_bl``; otherwise the final
            step is ``max_sharpe.max_sharpe_weights`` on the posterior.

    Returns:
        ``(weights, diagnostics)`` — ``diagnostics`` includes
        ``"pi"`` (implied equilibrium returns), ``"mu_bl"``,
        ``"views_applied"``, plus whatever the downstream
        mean-variance/max-Sharpe call's own diagnostics contain under
        ``"final_solve"``.
    """
    n = cov.shape[0]
    market_weights = np.asarray(market_weights, dtype=float)
    if market_weights.shape != (n,):
        raise ValueError(f"market_weights must have shape ({n},), got {market_weights.shape}")

    pi = implied_equilibrium_returns(cov, market_weights, risk_aversion)

    if P is None and Q is None:
        w = market_weights * (total / market_weights.sum())
        return w, {
            "pi": pi,
            "mu_bl": pi,
            "views_applied": 0,
            "note": "no views supplied -- returning the (rescaled) reference market_weights directly",
        }

    mu_bl, sigma_bl, bl_diag = black_litterman_posterior(
        cov, pi, tau=tau, P=P, Q=Q, confidences=confidences
    )

    if target_return is not None:
        w, final_diag = mean_variance.target_return_weights(
            mu_bl, sigma_bl, target_return, long_only=long_only, max_weight=max_weight, total=total
        )
    else:
        w, final_diag = max_sharpe.max_sharpe_weights(
            mu_bl, sigma_bl, risk_free=risk_free, long_only=long_only, max_weight=max_weight, total=total
        )

    diagnostics = {
        "pi": pi,
        "mu_bl": mu_bl,
        "final_solve": final_diag,
        **bl_diag,
    }
    return w, diagnostics
