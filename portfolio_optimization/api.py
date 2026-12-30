"""Unified entry point: ``optimize_portfolio``.

Decides alignment -> validation -> covariance/mean estimation -> method
dispatch, and always attaches the standard disclaimer. See the package
``__init__.py`` and ``README.md`` for the full picture; this module is
intentionally thin — each method's own module has the actual math and its
specific caveats.
"""
from __future__ import annotations

from typing import Literal

import numpy as np

from portfolio_optimization import black_litterman, max_sharpe, mean_variance, risk_parity
from portfolio_optimization.stats import align_returns, estimate_mean_cov
from portfolio_optimization.types import CandidateSeries, OptimizationResult

STANDARD_DISCLAIMER = (
    "This result is a mathematical calculation derived from historical statistical "
    "properties of the supplied return series (covariance/mean estimates and the "
    "chosen optimization method's first-order conditions). It is NOT investment "
    "advice, NOT a recommendation, and NOT a guarantee or prediction of future "
    "performance. Historical covariance/correlation relationships are well known to "
    "break down in exactly the conditions (market stress, regime shifts, crypto-"
    "specific liquidity/contagion events) where portfolio risk control matters most "
    "-- do not treat this output as reliable under those conditions. Review every "
    "entry in `warnings` and `diagnostics` before acting on `weights`."
)

Method = Literal["risk_parity", "min_variance", "target_return", "max_sharpe", "black_litterman"]


def optimize_portfolio(
    candidates: list[CandidateSeries],
    method: Method,
    total_weight: float = 1.0,
    max_weight: float | None = None,
    shrinkage_intensity: float | None = None,
    risk_budgets: dict[str, float] | None = None,
    risk_free: float = 0.0,
    target_return: float | None = None,
    long_only: bool = True,
    market_weights: dict[str, float] | None = None,
    bl_risk_aversion: float = 2.5,
    bl_tau: float = 0.05,
    bl_views: list[dict] | None = None,
) -> OptimizationResult:
    """Compute portfolio weights for a list of generic candidates.

    Args:
        candidates: 2+ :class:`CandidateSeries` (id + historical periodic
            returns). See ``stats.align_returns`` for how differing
            history lengths are handled (truncated to the shortest,
            most-recent common window).
        method: ``"risk_parity"``, ``"min_variance"``, ``"target_return"``
            (needs ``target_return``), ``"max_sharpe"``, or
            ``"black_litterman"`` (needs ``market_weights``; ``bl_views``
            optional).
        total_weight: Sum the output weights are normalized to (default
            1.0 — a fully-invested, unlevered book from the caller's
            point of view; the caller multiplies by actual capital).
        max_weight: Optional per-candidate weight cap (concentration
            guard rail — see each method's own module for exactly how/
            whether it is enforced exactly or approximately).
        shrinkage_intensity: Forwarded to
            ``stats.estimate_mean_cov`` — ``None`` auto-selects from the
            sample's condition number.
        risk_budgets: Only used by ``method="risk_parity"``; ``{candidate_id:
            budget}``, defaults to equal budgets when omitted. Must cover
            every candidate id if provided.
        risk_free: Only used by ``"max_sharpe"``/``"black_litterman"`` (no
            target_return) — must be in the same period as the input
            returns (see ``max_sharpe.py`` limitation 3).
        target_return: Required for ``method="target_return"``; optional
            for ``"black_litterman"`` (switches its final step from
            max-Sharpe to target-return on the posterior).
        long_only: Applies to ``"min_variance"``, ``"target_return"``,
            ``"max_sharpe"``, ``"black_litterman"``. ``"risk_parity"`` is
            always long-only by construction (see its module docstring).
        market_weights: Required for ``method="black_litterman"``;
            ``{candidate_id: weight}`` reference portfolio for reverse
            optimization. **Read ``black_litterman.py``'s "Known
            limitations" point 2 before picking a value** — there is no
            default that is obviously correct for either multi-strategy
            or multi-pair use cases, so this function does *not* silently
            default it the way other optional parameters are defaulted;
            omitting it with ``method="black_litterman"`` raises.
        bl_risk_aversion, bl_tau: Black-Litterman scalars — see
            ``black_litterman.py``.
        bl_views: Only used by ``"black_litterman"``. Each dict:
            ``{"assets": {candidate_id: exposure, ...}, "q": expected_return,
            "confidence": optional float in (0,1]}``. E.g.
            ``{"assets": {"BTC": 1.0}, "q": 0.001, "confidence": 0.6}`` is
            an absolute view "BTC's return is 0.001 this period, 0.6
            confidence"; ``{"assets": {"BTC": 1.0, "ETH": -1.0}, "q": 0.0005}``
            is a relative view "BTC outperforms ETH by 0.0005".

    Returns:
        :class:`OptimizationResult`. ``result.disclaimer`` is always the
        fixed :data:`STANDARD_DISCLAIMER` string.

    Raises:
        ValueError / stats.InsufficientDataError: invalid input shape, or
            too little history for a reliable covariance estimate (see
            ``stats.validate_sample_size``) -- this function deliberately
            refuses to return a result rather than silently returning
            unreliable weights in that case.
    """
    warn_list: list[str] = []
    aligned = align_returns(candidates)
    if aligned.truncated_from:
        warn_list.append(
            f"{len(aligned.truncated_from)} candidate(s) had more history than the "
            f"common window and were truncated to the most recent {aligned.n_obs} "
            f"observations: {aligned.truncated_from}"
        )

    mean, cov, shrinkage_used = estimate_mean_cov(
        aligned, warn_list, shrinkage_intensity=shrinkage_intensity
    )
    ids = aligned.ids

    diagnostics: dict = {
        "n_obs": aligned.n_obs,
        "n_assets": aligned.n_assets,
        "shrinkage_intensity_used": shrinkage_used,
    }

    if method == "risk_parity":
        budgets_arr = None
        if risk_budgets is not None:
            missing = set(ids) - set(risk_budgets.keys())
            if missing:
                raise ValueError(f"risk_budgets missing entries for: {missing}")
            budgets_arr = np.array([risk_budgets[i] for i in ids])
        w, solver_diag = risk_parity.risk_parity_weights(
            cov, risk_budgets=budgets_arr, total=total_weight, max_weight=max_weight
        )

    elif method == "min_variance":
        w, solver_diag = mean_variance.min_variance_weights(
            cov, long_only=long_only, max_weight=max_weight, total=total_weight
        )

    elif method == "target_return":
        if target_return is None:
            raise ValueError("method='target_return' requires target_return to be set")
        w, solver_diag = mean_variance.target_return_weights(
            mean, cov, target_return, long_only=long_only, max_weight=max_weight, total=total_weight
        )

    elif method == "max_sharpe":
        w, solver_diag = max_sharpe.max_sharpe_weights(
            mean, cov, risk_free=risk_free, long_only=long_only, max_weight=max_weight, total=total_weight
        )

    elif method == "black_litterman":
        if market_weights is None:
            raise ValueError(
                "method='black_litterman' requires market_weights (a reference "
                "portfolio for reverse optimization) -- there is no safe default; "
                "see black_litterman.py 'Known limitations' point 2"
            )
        missing = set(ids) - set(market_weights.keys())
        if missing:
            raise ValueError(f"market_weights missing entries for: {missing}")
        mkt_arr = np.array([market_weights[i] for i in ids])

        P = Q = conf = None
        if bl_views:
            P = np.zeros((len(bl_views), len(ids)))
            Q = np.zeros(len(bl_views))
            conf = np.ones(len(bl_views))
            id_index = {cid: idx for idx, cid in enumerate(ids)}
            for k, view in enumerate(bl_views):
                for cid, exposure in view["assets"].items():
                    if cid not in id_index:
                        raise ValueError(f"bl_views references unknown candidate id {cid!r}")
                    P[k, id_index[cid]] = exposure
                Q[k] = view["q"]
                if "confidence" in view and view["confidence"] is not None:
                    conf[k] = view["confidence"]

        w, solver_diag = black_litterman.black_litterman_weights(
            cov,
            mkt_arr,
            risk_aversion=bl_risk_aversion,
            tau=bl_tau,
            P=P,
            Q=Q,
            confidences=conf,
            target_return=target_return,
            risk_free=risk_free,
            long_only=long_only,
            max_weight=max_weight,
            total=total_weight,
        )

    else:
        raise ValueError(f"unknown method {method!r}")

    diagnostics.update(solver_diag)
    weights = {cid: float(wi) for cid, wi in zip(ids, w)}

    return OptimizationResult(
        method=method,
        weights=weights,
        total_weight=total_weight,
        diagnostics=diagnostics,
        warnings=warn_list,
        disclaimer=STANDARD_DISCLAIMER,
    )
