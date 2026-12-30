"""Mean-Variance (Markowitz) optimization: minimum-variance and target-return.

**Mathematical setup**: given an expected-return vector ``mu`` and
covariance matrix ``Sigma`` over ``N`` candidates, the classic Markowitz
problem is

    minimize_w   w' Sigma w
    subject to   sum(w) = total
                 mu' w = target_return     (target-return variant only)
                 w >= 0                    (long_only=True only)
                 w <= max_weight           (if max_weight is set)

i.e. the minimum-variance portfolio either unconditionally (min-variance)
or for a given required expected return (target-return) — two points on
(or, under the long-only/cap constraints, bounding) the efficient
frontier.

**Known limitations — read before using, especially the return part**:

1. ``Sigma`` (covariance) is relatively stable and estimable from history
   — that is risk parity's and min-variance's comparative advantage.
   ``mu`` (expected return) is **not**: the sample mean of historical
   returns is a famously high-variance, low-information estimator of
   *future* expected return (its standard error shrinks only with
   ``sqrt(T)``, and typical financial return volatility dwarfs typical
   mean return, so ``T`` would need to be very large — often longer than
   any realistic regime-stable history — for the sample mean to be
   trustworthy). Markowitz optimization is well known in the literature
   to be extremely sensitive to small changes in ``mu`` ("Markowitz
   optimization is an error-maximizing machine" is a common paraphrase of
   Michaud (1989)) — tiny differences in estimated returns between
   candidates can flip the optimizer into extreme, unstable corner
   solutions. **Nothing in this module corrects that** — it is a property
   of the mean-variance objective itself, not a bug. Options actually
   mitigating it (shrinking ``mu`` toward a common prior, or avoiding the
   need for ``mu`` altogether) are Black-Litterman
   (``portfolio_optimization/black_litterman.py``) and risk parity
   (``portfolio_optimization/risk_parity.py``) respectively — prefer one
   of those over feeding a raw historical sample mean into
   ``target_return_weights``/``mean_sharpe`` whenever possible.
2. The minimum sample-size / covariance positive-definiteness checks are
   performed upstream by ``stats.estimate_mean_cov`` before these
   functions are ever called from ``api.optimize_portfolio`` — if you
   call ``min_variance_weights``/``target_return_weights`` directly with
   your own ``cov``, you are responsible for that validation yourself.
3. ``long_only=True`` is solved via scipy SLSQP when available, else a
   numpy fallback (penalty-method projected gradient descent for the
   target-return case) that only **approximately** satisfies the return
   constraint — see ``qp_backend.solve_target_return``'s docstring and
   check ``diagnostics["return_gap"]``.
4. ``max_weight`` bounds single-asset concentration but does nothing
   about the model's underlying estimation-error sensitivity described
   in (1).
"""
from __future__ import annotations

import numpy as np

from portfolio_optimization import qp_backend


def min_variance_weights(
    cov: np.ndarray,
    long_only: bool = True,
    max_weight: float | None = None,
    total: float = 1.0,
) -> tuple[np.ndarray, dict]:
    """Minimum-variance portfolio: minimize w'Sigma w s.t. sum(w)=total [, constraints].

    Does not use expected returns — only the covariance structure — so
    it is not subject to limitation (1) above the way
    ``target_return_weights``/max-Sharpe are, but it still assumes
    ``cov`` itself is a reliable forward-looking estimate (see
    ``stats.py`` module docstring and the README for covariance-specific
    caveats).
    """
    return qp_backend.solve_min_variance(cov, long_only=long_only, max_weight=max_weight, total=total)


def target_return_weights(
    mean: np.ndarray,
    cov: np.ndarray,
    target_return: float,
    long_only: bool = True,
    max_weight: float | None = None,
    total: float = 1.0,
) -> tuple[np.ndarray, dict]:
    """Minimum-variance portfolio for a given required expected return.

    See module docstring limitation (1): ``mean`` is almost always the
    weakest input here. Read ``diagnostics`` after calling — when
    ``long_only=True`` and the numpy fallback is used, check
    ``diagnostics["return_gap"]`` to see how exactly the target was hit.
    """
    return qp_backend.solve_target_return(
        mean, cov, target_return, long_only=long_only, max_weight=max_weight, total=total
    )
