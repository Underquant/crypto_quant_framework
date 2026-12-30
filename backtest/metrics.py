"""Performance metrics computed from a backtest's equity curve and fill log.

Every function here is a pure, deterministic calculation over caller-supplied numbers
-- no network access, no external data, nothing "looked up". See
``tests/test_backtest_metrics.py`` for worked examples with hand-computed expected
values.

Disclaimer (repeated in ``backtest/README.md`` -- intentionally, so it travels with
the numbers wherever this module's output is shown): these are backtest statistics
over a specific historical window, using a simplified, strategy-paradigm reference
implementation and a simplified cost model. They are not a claim that any strategy
"performed well" or "would perform well going forward" -- past performance in a
backtest does not represent future results, and a different window, cost assumption,
or fill-price rule can change every number here substantially.
"""
from __future__ import annotations

import math
from dataclasses import dataclass
from decimal import Decimal

from core.timestamp import Timestamp


@dataclass(frozen=True, slots=True)
class BacktestMetrics:
    total_return_pct: Decimal
    max_drawdown_pct: Decimal
    sharpe_ratio: Decimal | None
    win_rate_pct: Decimal | None
    profit_factor: Decimal | None
    num_trades: int
    num_bars: int


def compute_total_return_pct(equity_curve: list[tuple[Timestamp, Decimal]]) -> Decimal:
    if len(equity_curve) < 2:
        return Decimal("0")
    start = equity_curve[0][1]
    end = equity_curve[-1][1]
    if start == 0:
        return Decimal("0")
    return (end - start) / start * Decimal("100")


def compute_max_drawdown_pct(equity_curve: list[tuple[Timestamp, Decimal]]) -> Decimal:
    """Largest peak-to-trough decline over the equity curve, as a positive percentage
    (0 means the equity curve never fell below its running peak)."""
    peak: Decimal | None = None
    max_drawdown = Decimal("0")
    for _, equity in equity_curve:
        if peak is None or equity > peak:
            peak = equity
        if peak is not None and peak > 0:
            drawdown = (peak - equity) / peak
            if drawdown > max_drawdown:
                max_drawdown = drawdown
    return max_drawdown * Decimal("100")


def compute_sharpe_ratio(
    equity_curve: list[tuple[Timestamp, Decimal]],
    *,
    bars_per_year: Decimal | None = None,
    risk_free_rate_per_bar: Decimal = Decimal("0"),
) -> Decimal | None:
    """Sharpe ratio of per-bar equity returns, optionally annualized.

    Returns ``None`` when there are too few bars (<3) or the per-bar return series has
    zero variance (division by zero would otherwise be silently masked as 0, which
    reads as "no risk" rather than "undefined/not meaningful here").

    ``bars_per_year`` must be supplied by the caller based on the actual bar interval
    used for the backtest (e.g. ``365 * 24`` for 1h bars, ``365`` for 1d bars) -- this
    module has no notion of calendar time beyond the ``Timestamp`` values it is given
    and does not guess an interval from them.
    """
    if len(equity_curve) < 3:
        return None
    returns: list[float] = []
    for i in range(1, len(equity_curve)):
        prev = equity_curve[i - 1][1]
        cur = equity_curve[i][1]
        if prev == 0:
            continue
        returns.append(float((cur - prev) / prev) - float(risk_free_rate_per_bar))
    if len(returns) < 2:
        return None
    mean = sum(returns) / len(returns)
    variance = sum((r - mean) ** 2 for r in returns) / (len(returns) - 1)
    std = math.sqrt(variance)
    if std == 0:
        return None
    sharpe_per_bar = mean / std
    if bars_per_year is not None:
        sharpe = sharpe_per_bar * math.sqrt(float(bars_per_year))
    else:
        sharpe = sharpe_per_bar
    return Decimal(str(sharpe))


def compute_win_rate_and_profit_factor(
    closing_pnls: list[Decimal],
) -> tuple[Decimal | None, Decimal | None, int]:
    """``closing_pnls`` is the list of realized-PnL amounts from fills that closed or
    reduced a position (see ``backtest/engine.py``'s ``BacktestFill.realized_pnl``) --
    callers should exclude funding settlements and opening/increasing fills (both
    carry ``realized_pnl == 0`` from the engine) before calling this.

    Returns ``(win_rate_pct, profit_factor, num_trades)``; the first two are ``None``
    when there are no closing trades to compute a rate from (0/0 is undefined, not 0%).
    ``profit_factor`` (gross profit / gross loss, i.e. \"\u76c8\u4e8f\u6bd4\") is ``None`` when there
    were no losing trades (division by zero would otherwise be silently reported as an
    infinite or undefined ratio).
    """
    num_trades = len(closing_pnls)
    if num_trades == 0:
        return None, None, 0
    wins = [p for p in closing_pnls if p > 0]
    losses = [p for p in closing_pnls if p < 0]
    win_rate_pct = Decimal(len(wins)) / Decimal(num_trades) * Decimal("100")
    gross_profit = sum(wins, Decimal("0"))
    gross_loss = abs(sum(losses, Decimal("0")))
    profit_factor = (gross_profit / gross_loss) if gross_loss > 0 else None
    return win_rate_pct, profit_factor, num_trades


def compute_metrics(
    equity_curve: list[tuple[Timestamp, Decimal]],
    closing_pnls: list[Decimal],
    *,
    bars_per_year: Decimal | None = None,
) -> BacktestMetrics:
    win_rate_pct, profit_factor, num_trades = compute_win_rate_and_profit_factor(closing_pnls)
    return BacktestMetrics(
        total_return_pct=compute_total_return_pct(equity_curve),
        max_drawdown_pct=compute_max_drawdown_pct(equity_curve),
        sharpe_ratio=compute_sharpe_ratio(equity_curve, bars_per_year=bars_per_year),
        win_rate_pct=win_rate_pct,
        profit_factor=profit_factor,
        num_trades=num_trades,
        num_bars=len(equity_curve),
    )
