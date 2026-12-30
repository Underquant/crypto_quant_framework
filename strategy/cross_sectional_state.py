"""Shared rolling market-data state and statistics for cross-sectional strategies.

The framework's ``Strategy.on_market_data`` contract is incremental (one
``MarketSnapshot`` at a time) and Decimal-based. Cross-sectional models
(three-factor ranking, CAPM/mean-variance) additionally need an aligned
multi-asset return matrix. This module provides that bridge without pandas or
any external dependency:

* :class:`CrossSectionalHistory` keeps bounded timestamped price histories per
  canonical symbol and returns **strictly timestamp-aligned** simple returns
  (intersection of timestamps across the requested universe), avoiding the
  unaligned ``DataFrame.unstack`` / silent ``dropna`` pitfalls of naive
  notebook implementations.
* Small pure-Python statistics helpers (mean, sample stdev, cross-sectional
  z-score with winsorization, beta, clipping) used by the ported strategies.
"""
from __future__ import annotations

from collections import deque
from dataclasses import dataclass, field
from math import isfinite
from typing import Sequence


@dataclass
class CrossSectionalHistory:
    """Bounded per-symbol price history with strict timestamp alignment."""

    maxlen: int = 500
    _prices: dict[str, deque[tuple[int, float]]] = field(default_factory=dict)

    def update(self, symbol: str, ts_ms: int, price: float) -> None:
        if not isfinite(price) or price <= 0:
            return
        rows = self._prices.setdefault(symbol, deque(maxlen=max(4, self.maxlen)))
        if rows and rows[-1][0] == ts_ms:
            rows[-1] = (ts_ms, price)
            return
        if rows and ts_ms < rows[-1][0]:
            return  # out-of-order sample: ignore rather than corrupt the series
        rows.append((int(ts_ms), float(price)))

    def last_price(self, symbol: str) -> float | None:
        rows = self._prices.get(symbol)
        return rows[-1][1] if rows else None

    def last_ts_ms(self, symbol: str) -> int | None:
        rows = self._prices.get(symbol)
        return rows[-1][0] if rows else None

    def bar_count(self, symbol: str) -> int:
        return len(self._prices.get(symbol, ()))

    def aligned_returns(
        self, symbols: Sequence[str], lookback: int
    ) -> tuple[list[int], dict[str, list[float]]]:
        """Return ``(timestamps, {symbol: periodic_returns})`` on common timestamps.

        ``lookback`` is the number of *return* observations (so ``lookback + 1``
        aligned price points are required). Symbols with no history produce empty
        lists, and the caller decides whether to skip them rather than silently
        forward-filling stale prices.
        """
        if not symbols or lookback < 1:
            return [], {}
        sets = [set(ts for ts, _ in self._prices.get(s, ())) for s in symbols]
        common = set.intersection(*sets) if sets else set()
        if len(common) < 2:
            return [], {}
        ts = sorted(common)[-(lookback + 1) :]
        out: dict[str, list[float]] = {}
        for s in symbols:
            prices = dict(self._prices.get(s, ()))
            closes = [prices[t] for t in ts]
            out[s] = [closes[i] / closes[i - 1] - 1.0 for i in range(1, len(closes))]
        return ts[1:], out


def mean(values: Sequence[float]) -> float:
    return sum(values) / len(values) if values else 0.0


def stdev(values: Sequence[float]) -> float:
    n = len(values)
    if n < 2:
        return 0.0
    m = mean(values)
    var = sum((v - m) ** 2 for v in values) / (n - 1)
    return var**0.5


def clamp(value: float, low: float, high: float) -> float:
    return max(low, min(high, value))


def winsorize(values: dict[str, float], limit: float = 3.0) -> dict[str, float]:
    return {k: clamp(v, -limit, limit) for k, v in values.items()}


def zscore(values: dict[str, float], *, winsor: float = 3.0) -> dict[str, float]:
    """Cross-sectional z-score; returns zeros when dispersion is zero/degenerate."""
    if not values:
        return {}
    m = mean(list(values.values()))
    sd = stdev(list(values.values()))
    if sd <= 1e-12 or not isfinite(sd):
        return {k: 0.0 for k in values}
    return {k: clamp((v - m) / sd, -winsor, winsor) for k, v in values.items()}


def beta(asset_returns: Sequence[float], market_returns: Sequence[float], *, shrink_to: float = 1.0, shrink: float = 0.0) -> float:
    """OLS beta of asset vs market, shrunk toward ``shrink_to`` by ``shrink``."""
    n = min(len(asset_returns), len(market_returns))
    if n < 3:
        return shrink_to
    a, m = asset_returns[-n:], market_returns[-n:]
    ma, mm = mean(a), mean(m)
    cov = sum((x - ma) * (y - mm) for x, y in zip(a, m)) / (n - 1)
    var = sum((y - mm) ** 2 for y in m) / (n - 1)
    if var <= 1e-12:
        return shrink_to
    raw = cov / var
    return (1.0 - shrink) * raw + shrink * shrink_to


def normalize_long_short(
    scores: dict[str, float],
    *,
    num_longs: int,
    num_shorts: int,
    max_gross_leverage: float,
    max_single_weight: float,
) -> dict[str, float]:
    """Rank assets by score, take top/bottom N and build a dollar-neutral book.

    Long and short legs each get equal weight scaled so that ``sum(|w|)`` equals
    ``max_gross_leverage`` (net exposure ~0), then a hard per-symbol cap is
    applied and the gross cap is re-enforced. No symbol ever gets both a long
    and a short allocation.
    """
    if not scores or max_gross_leverage <= 0 or max_single_weight <= 0:
        return {}
    ranked = sorted(scores, key=lambda s: scores[s], reverse=True)
    longs = ranked[: max(0, num_longs)]
    shorts = [s for s in ranked[-max(0, num_shorts) :] if s not in longs] if num_shorts > 0 else []
    n_legs = (len(longs) + len(shorts))
    if n_legs == 0:
        return {}
    # Dollar-neutral: each leg targets half of gross leverage, distributed equally.
    gross = max_gross_leverage
    leg_notional = gross / 2.0
    w: dict[str, float] = {s: 0.0 for s in scores}
    if longs:
        per_long = min(leg_notional / len(longs), max_single_weight)
        for s in longs:
            w[s] = per_long
    if shorts:
        per_short = min(leg_notional / len(shorts), max_single_weight)
        for s in shorts:
            w[s] = -per_short
    active = {k: v for k, v in w.items() if abs(v) > 1e-12}
    total = sum(abs(v) for v in active.values())
    if total > gross:
        active = {k: v * gross / total for k, v in active.items()}
    return active
