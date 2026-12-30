"""Generic input/output types for the portfolio_optimization package.

Deliberately decoupled from this repository's own domain concepts
(``strategy_instance``, trading-pair ``Symbol``, etc.) — see the README's
"Input/output contract" section. A ``CandidateSeries`` is just "something
identified by a string id that has a periodic-return history"; it is the
caller's job to decide whether that id names a strategy instance, a
trading pair, or anything else.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Sequence


@dataclass(frozen=True, slots=True)
class CandidateSeries:
    """One optimization candidate: an id plus its historical periodic returns.

    Attributes:
        id: Opaque, caller-defined identifier (e.g. a strategy instance id
            such as ``"momentum_rotation#1"``, or a trading-pair canonical
            key such as ``"binance:BTC/USDT:SPOT"``). This module attaches
            no meaning to the string beyond using it as a dict key in the
            output weights.
        returns: Periodic returns (e.g. daily simple returns), **not
            prices** — the caller must already have converted a price/NAV
            series to period-over-period returns
            (``r_t = price_t / price_{t-1} - 1``) before calling this
            package. Must be ordered chronologically oldest -> newest.
            Must all be finite floats; ``NaN``/``inf`` are rejected by
            :func:`portfolio_optimization.stats.align_returns`.
    """

    id: str
    returns: Sequence[float]


@dataclass(frozen=True, slots=True)
class OptimizationResult:
    """Output of any method in this package.

    Attributes:
        method: Which method produced this result
            (``"risk_parity"``, ``"min_variance"``, ``"target_return"``,
            ``"max_sharpe"``, ``"black_litterman"``).
        weights: ``{candidate_id: weight}``. Weights sum to ``total_weight``
            (see below) up to floating-point tolerance. The caller is
            responsible for multiplying these by an actual capital amount
            or leverage budget — this package never touches money, only
            dimensionless weights.
        total_weight: The sum the weights were normalized to (default
            ``1.0``; a caller wanting a leveraged or partially-invested
            book passes a different ``total_weight`` into the solver and
            that value is echoed back here).
        diagnostics: Free-form dict of solver internals useful for
            debugging/auditing (iteration counts, convergence flags,
            condition numbers, shrinkage intensity used, which backend
            solved a QP, etc.) — see each method's own module docstring for
            what it puts here.
        warnings: Human-readable strings describing any data-quality or
            numerical caveats specific to *this* call (e.g. "sample size
            is only 1.8x the asset count; covariance estimate is noisy").
            Always read this list — an empty list does not mean the
            result is reliable, it only means no built-in heuristic fired.
        disclaimer: Always populated with the fixed, non-skippable
            disclaimer text (see :data:`portfolio_optimization.STANDARD_DISCLAIMER`).
            Any UI or log line that surfaces ``weights`` must surface this
            too.
    """

    method: str
    weights: dict[str, float]
    total_weight: float
    diagnostics: dict = field(default_factory=dict)
    warnings: list[str] = field(default_factory=list)
    disclaimer: str = ""
