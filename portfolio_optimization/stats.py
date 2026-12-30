"""Historical-return alignment, mean/covariance estimation, shrinkage, validation.

This module contains the data-quality machinery that mean-variance-style
methods critically depend on (see README "Known limitations"): a sample
covariance matrix estimated from too few observations is noisy and can be
singular/ill-conditioned, and a sample mean of returns is an extremely
high-variance estimator of the *true* expected return. Nothing here makes
those statistical facts go away — it only detects them, refuses to produce
silently-unreliable output where feasible, and offers a (documented,
simplified) shrinkage estimator as a partial mitigation for the covariance
side specifically.
"""
from __future__ import annotations

import warnings
from dataclasses import dataclass

import numpy as np

from portfolio_optimization.types import CandidateSeries

# Hard floor: below this many observations we refuse to compute a sample
# covariance at all (it would be mathematically singular whenever
# n_obs <= n_assets, and numerically garbage close to that boundary even
# when technically invertible).
MIN_OBSERVATIONS_ABSOLUTE = 5

# Recommended floor: below n_assets * this multiple of observations, the
# covariance estimate is accepted but flagged with a warning. There is no
# universal "safe" multiple -- 10x-20x the asset count is a commonly cited
# rule of thumb for sample covariance stability, not a guarantee of any
# kind. See README "Known limitations".
RECOMMENDED_OBS_PER_ASSET = 10


class InsufficientDataError(ValueError):
    """Raised when the input history is too short to compute a usable estimate."""


@dataclass
class AlignedReturns:
    ids: list[str]
    matrix: np.ndarray  # shape (T, N), T observations x N candidates
    n_obs: int
    n_assets: int
    truncated_from: dict[str, int]
    """{candidate_id: original_length} for any series longer than the common window."""


def align_returns(candidates: list[CandidateSeries]) -> AlignedReturns:
    """Validate and align candidate return series into a common (T, N) matrix.

    Alignment rule: every candidate's return series is truncated to the
    **most recent** ``T`` observations, where ``T`` is the length of the
    shortest series in the input. This assumes the caller has already
    aligned timestamps across candidates (i.e. index ``k`` from the end
    means "the same period" for every candidate) -- this module has no
    timestamp information to verify that itself; passing misaligned
    series (e.g. different sampling calendars) will silently produce a
    meaningless covariance matrix. Aligning timestamps is the caller's
    responsibility.

    Raises:
        ValueError: fewer than 2 candidates, a candidate with zero-length
            returns, or any non-finite (NaN/inf) value found.
    """
    if len(candidates) < 2:
        raise ValueError(
            f"need at least 2 candidates to optimize a portfolio, got {len(candidates)}"
        )
    ids = [c.id for c in candidates]
    if len(set(ids)) != len(ids):
        raise ValueError(f"duplicate candidate ids are not allowed: {ids}")

    lengths = {c.id: len(c.returns) for c in candidates}
    for cid, length in lengths.items():
        if length == 0:
            raise ValueError(f"candidate {cid!r} has an empty returns series")

    min_len = min(lengths.values())
    truncated_from = {cid: length for cid, length in lengths.items() if length > min_len}

    columns = []
    for c in candidates:
        arr = np.asarray(c.returns[-min_len:], dtype=float)
        if not np.all(np.isfinite(arr)):
            raise ValueError(f"candidate {c.id!r} returns contain NaN/inf values")
        columns.append(arr)

    matrix = np.column_stack(columns)  # (T, N)
    return AlignedReturns(
        ids=ids,
        matrix=matrix,
        n_obs=min_len,
        n_assets=len(ids),
        truncated_from=truncated_from,
    )


def validate_sample_size(n_obs: int, n_assets: int, warn_list: list[str]) -> None:
    """Enforce the hard floor and append a warning when below the recommended floor.

    Raises:
        InsufficientDataError: ``n_obs`` is at/below either the absolute
            floor or the asset count itself (covariance would be exactly
            singular or the estimate is statistically meaningless).
    """
    if n_obs <= n_assets:
        raise InsufficientDataError(
            f"n_obs={n_obs} must exceed n_assets={n_assets}; the sample covariance "
            "matrix is mathematically singular (rank <= n_obs - 1 < n_assets) and no "
            "shrinkage can recover genuine information that was never in the sample. "
            "Collect more history or reduce the candidate set."
        )
    if n_obs < MIN_OBSERVATIONS_ABSOLUTE:
        raise InsufficientDataError(
            f"n_obs={n_obs} is below the absolute floor of {MIN_OBSERVATIONS_ABSOLUTE} "
            "observations; refusing to compute a covariance estimate from this little data."
        )
    if n_obs < n_assets * RECOMMENDED_OBS_PER_ASSET:
        warn_list.append(
            f"n_obs={n_obs} is less than {RECOMMENDED_OBS_PER_ASSET}x the number of "
            f"assets ({n_assets}); the covariance estimate is likely noisy. Consider "
            "more history, fewer candidates, or a larger shrinkage_intensity."
        )


def sample_mean_cov(matrix: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Sample mean (per-period) and sample covariance (ddof=1) of an (T, N) return matrix."""
    mean = matrix.mean(axis=0)
    if matrix.shape[0] < 2:
        raise InsufficientDataError("need at least 2 observations to compute a covariance")
    cov = np.cov(matrix, rowvar=False, ddof=1)
    cov = np.atleast_2d(cov)
    return mean, cov


def shrink_covariance(
    cov: np.ndarray, shrinkage_intensity: float
) -> np.ndarray:
    """Shrink a sample covariance matrix toward a scaled-identity (diagonal) target.

    ``shrunk = (1 - delta) * cov + delta * avg_var * I``, where ``avg_var``
    is the mean of ``cov``'s diagonal (so the shrinkage target has the same
    average variance, no covariance/correlation between assets).

    This is a **simplified** shrinkage estimator, not the full Ledoit-Wolf
    (2004) optimal-shrinkage-intensity estimator (which derives ``delta``
    analytically from the data to minimize expected estimation loss). It
    is included so a pathologically small sample does not hand an
    ill-conditioned or singular matrix straight to a matrix inversion;
    picking ``delta`` is the caller's/``stats.auto_shrinkage_intensity``'s
    job, not this function's. ``delta=0`` returns ``cov`` unchanged;
    ``delta=1`` returns a fully diagonal matrix (always invertible unless a
    variance is itself exactly zero).
    """
    if not (0.0 <= shrinkage_intensity <= 1.0):
        raise ValueError(f"shrinkage_intensity must be in [0, 1], got {shrinkage_intensity}")
    n = cov.shape[0]
    avg_var = float(np.trace(cov)) / n
    target = avg_var * np.eye(n)
    return (1.0 - shrinkage_intensity) * cov + shrinkage_intensity * target


def auto_shrinkage_intensity(
    cov: np.ndarray, n_obs: int, condition_number_limit: float = 1e8
) -> float:
    """Pick a shrinkage intensity heuristically from the sample's condition number.

    This is a crude, documented-as-such heuristic (not Ledoit-Wolf):
    ``delta = clip((cond(cov) - limit) / cond(cov), 0, 0.9)`` when
    ``cond(cov) > limit`` and the matrix is additionally checked for a
    non-positive minimum eigenvalue (numerically singular/indefinite),
    forcing ``delta`` up to at least 0.5 in that case. Returns ``0.0`` when
    the matrix is already well-conditioned. Always review
    ``diagnostics["shrinkage_intensity"]`` in the result rather than
    assuming this picked something sensible for your data.
    """
    eigvals = np.linalg.eigvalsh(cov)
    min_eig = float(eigvals.min())
    if min_eig <= 0:
        return 0.5
    cond = float(np.linalg.cond(cov))
    if cond <= condition_number_limit:
        return 0.0
    delta = (cond - condition_number_limit) / cond
    return float(np.clip(delta, 0.0, 0.9))


def estimate_mean_cov(
    aligned: AlignedReturns,
    warn_list: list[str],
    shrinkage_intensity: float | None = None,
) -> tuple[np.ndarray, np.ndarray, float]:
    """Full pipeline: validate sample size, compute sample mean/cov, apply shrinkage.

    Args:
        shrinkage_intensity: ``None`` (default) auto-selects via
            :func:`auto_shrinkage_intensity`; a float in ``[0, 1]`` forces
            that intensity.

    Returns:
        ``(mean, cov, shrinkage_intensity_used)``.
    """
    validate_sample_size(aligned.n_obs, aligned.n_assets, warn_list)
    mean, cov = sample_mean_cov(aligned.matrix)

    if shrinkage_intensity is None:
        delta = auto_shrinkage_intensity(cov, aligned.n_obs)
    else:
        delta = float(shrinkage_intensity)
    if delta > 0:
        cov = shrink_covariance(cov, delta)
        warn_list.append(
            f"applied covariance shrinkage with intensity={delta:.3f} "
            "(sample covariance was ill-conditioned or intensity was forced)"
        )

    # Final hard check: refuse to hand back a matrix that still isn't
    # positive-definite after shrinkage rather than silently inverting
    # garbage downstream.
    eigvals = np.linalg.eigvalsh(cov)
    if eigvals.min() <= 1e-12:
        raise InsufficientDataError(
            "covariance matrix is not positive-definite even after shrinkage "
            f"(min eigenvalue={eigvals.min():.3e}); refusing to produce an optimization "
            "result from it. This usually means a candidate's returns are (near-)"
            "collinear with another's, or constant -- check the input data."
        )
    return mean, cov, delta
