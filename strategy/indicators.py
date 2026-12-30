"""Pure-python technical indicator helpers for the ``strategy/`` package.

These are generic, textbook indicator formulas (Simple/Exponential Moving
Average, Wilder's RSI, Bollinger Bands, MACD). They are standard public
quantitative-finance formulas, not copied from any third-party strategy
repository or codebase -- they exist purely so the strategy classes in this
package can compute signals directly from a rolling window of
``core.market_data.Candle`` closes (``Decimal`` in, ``Decimal`` out),
consistent with ``strategy/interfaces.py``'s Decimal-based contract, without
taking on a pandas/numpy dataframe pipeline dependency.

All functions are pure (no I/O, no mutation of inputs) and operate on a
plain ``Sequence[Decimal]`` of closing prices, oldest first. Where a series
needs ``period`` bars of warm-up before it can produce a value, the warm-up
slots are ``None`` so callers can detect "not enough history yet" instead of
silently acting on a zero/garbage value.
"""
from __future__ import annotations

from decimal import Decimal
from typing import Sequence


def sma(values: Sequence[Decimal], period: int) -> Decimal | None:
    """Simple moving average of the last ``period`` values, or ``None`` if not enough data."""
    if period <= 0:
        raise ValueError("period must be positive")
    if len(values) < period:
        return None
    window = values[-period:]
    return sum(window, Decimal(0)) / Decimal(period)


def stdev(values: Sequence[Decimal], period: int) -> Decimal | None:
    """Population standard deviation of the last ``period`` values, or ``None`` if not enough data."""
    if period <= 0:
        raise ValueError("period must be positive")
    if len(values) < period:
        return None
    window = values[-period:]
    mean = sum(window, Decimal(0)) / Decimal(period)
    variance = sum(((v - mean) ** 2 for v in window), Decimal(0)) / Decimal(period)
    return variance.sqrt()


def ema_series(values: Sequence[Decimal], period: int) -> list[Decimal | None]:
    """Exponential moving average, aligned index-for-index with ``values``.

    The first ``period - 1`` entries are ``None`` (not enough warm-up data).
    The seed value at index ``period - 1`` is the SMA of the first ``period``
    values, which is the conventional way to start an EMA series.
    """
    if period <= 0:
        raise ValueError("period must be positive")
    out: list[Decimal | None] = [None] * len(values)
    if len(values) < period:
        return out
    multiplier = Decimal(2) / Decimal(period + 1)
    seed = sum(values[:period], Decimal(0)) / Decimal(period)
    out[period - 1] = seed
    prev = seed
    for i in range(period, len(values)):
        cur = (values[i] - prev) * multiplier + prev
        out[i] = cur
        prev = cur
    return out


def bollinger_bands(
    values: Sequence[Decimal], period: int, num_std: Decimal
) -> tuple[Decimal | None, Decimal | None, Decimal | None]:
    """Return ``(lower, mid, upper)`` Bollinger Bands over the last ``period`` values.

    ``mid`` is the SMA; ``upper``/``lower`` are ``mid +/- num_std * stdev``.
    Returns ``(None, None, None)`` if there is not enough history yet.
    """
    mid = sma(values, period)
    sd = stdev(values, period)
    if mid is None or sd is None:
        return None, None, None
    offset = sd * num_std
    return mid - offset, mid, mid + offset


def rsi_series(values: Sequence[Decimal], period: int) -> list[Decimal | None]:
    """Wilder's RSI, aligned index-for-index with ``values``.

    Entries before index ``period`` (the first bar with a full ``period``-bar
    gain/loss window) are ``None``.
    """
    if period <= 0:
        raise ValueError("period must be positive")
    out: list[Decimal | None] = [None] * len(values)
    if len(values) < period + 1:
        return out

    gains: list[Decimal] = []
    losses: list[Decimal] = []
    for i in range(1, len(values)):
        change = values[i] - values[i - 1]
        gains.append(change if change > 0 else Decimal(0))
        losses.append(-change if change < 0 else Decimal(0))

    def _rsi_from(avg_gain: Decimal, avg_loss: Decimal) -> Decimal:
        if avg_loss == 0:
            return Decimal(100)
        rs = avg_gain / avg_loss
        return Decimal(100) - (Decimal(100) / (Decimal(1) + rs))

    avg_gain = sum(gains[:period], Decimal(0)) / Decimal(period)
    avg_loss = sum(losses[:period], Decimal(0)) / Decimal(period)
    out[period] = _rsi_from(avg_gain, avg_loss)

    for i in range(period, len(gains)):
        avg_gain = (avg_gain * (period - 1) + gains[i]) / Decimal(period)
        avg_loss = (avg_loss * (period - 1) + losses[i]) / Decimal(period)
        out[i + 1] = _rsi_from(avg_gain, avg_loss)

    return out


def macd_series(
    values: Sequence[Decimal], fast_period: int, slow_period: int, signal_period: int
) -> tuple[list[Decimal | None], list[Decimal | None], list[Decimal | None]]:
    """Return ``(macd_line, signal_line, histogram)``, each aligned with ``values``.

    ``macd_line = EMA(fast) - EMA(slow)``; ``signal_line`` is the EMA of
    ``macd_line`` over its own valid (non-``None``) values; ``histogram =
    macd_line - signal_line``.
    """
    fast_ema = ema_series(values, fast_period)
    slow_ema = ema_series(values, slow_period)
    macd_line: list[Decimal | None] = [
        (f - s) if (f is not None and s is not None) else None for f, s in zip(fast_ema, slow_ema)
    ]

    valid_idx = [i for i, v in enumerate(macd_line) if v is not None]
    signal_line: list[Decimal | None] = [None] * len(values)
    if len(valid_idx) >= signal_period:
        macd_valid_values = [macd_line[i] for i in valid_idx]  # type: ignore[misc]
        sig_ema = ema_series(macd_valid_values, signal_period)
        for j, idx in enumerate(valid_idx):
            signal_line[idx] = sig_ema[j]

    histogram: list[Decimal | None] = [
        (m - s) if (m is not None and s is not None) else None for m, s in zip(macd_line, signal_line)
    ]
    return macd_line, signal_line, histogram


def pct_change(values: Sequence[Decimal], period: int) -> Decimal | None:
    """Percentage change from ``period`` bars ago to the latest value, or ``None`` if not enough data.

    Used by momentum/rotation-style strategies as a simple "N-bar return"
    momentum score, e.g. ``pct_change(closes, 30)`` for a 30-bar lookback.
    """
    if period <= 0:
        raise ValueError("period must be positive")
    if len(values) < period + 1:
        return None
    base = values[-period - 1]
    if base == 0:
        return None
    return (values[-1] - base) / base
