"""Unit tests for ``backtest.metrics``.

Same verification disclosure as ``tests/test_backtest_cost_model.py`` -- checked with
``ast.parse()`` and written to this project's conventions; the underlying arithmetic
was additionally sanity-checked outside pytest as a standalone snippet with no project
imports. Not executed as ``pytest`` in this sandbox; see that file's docstring and
``execution/README.md`` "Testing" for the full, repeated disclosure.
"""
from __future__ import annotations

from decimal import Decimal

from core.timestamp import Timestamp

from backtest.metrics import (
    compute_max_drawdown_pct,
    compute_sharpe_ratio,
    compute_total_return_pct,
    compute_win_rate_and_profit_factor,
)


def _curve(values: list[float]) -> list[tuple[Timestamp, Decimal]]:
    return [(Timestamp.from_ms(i * 60_000), Decimal(str(v))) for i, v in enumerate(values)]


class TestTotalReturn:
    def test_simple_gain(self) -> None:
        curve = _curve([100, 110, 99, 121])
        assert compute_total_return_pct(curve) == Decimal("21")

    def test_single_point_curve_is_zero(self) -> None:
        assert compute_total_return_pct(_curve([100])) == Decimal("0")

    def test_zero_starting_equity_is_zero_not_a_crash(self) -> None:
        assert compute_total_return_pct(_curve([0, 50])) == Decimal("0")


class TestMaxDrawdown:
    def test_drawdown_measured_from_running_peak(self) -> None:
        curve = _curve([100, 110, 99, 121])
        # peak 110 -> trough 99 before the final recovery to 121
        expected = (Decimal("110") - Decimal("99")) / Decimal("110") * Decimal("100")
        assert compute_max_drawdown_pct(curve) == expected

    def test_monotonically_increasing_curve_has_zero_drawdown(self) -> None:
        curve = _curve([100, 105, 110, 120])
        assert compute_max_drawdown_pct(curve) == Decimal("0")

    def test_monotonically_decreasing_curve_drawdown_from_first_peak(self) -> None:
        curve = _curve([100, 90, 80, 70])
        expected = (Decimal("100") - Decimal("70")) / Decimal("100") * Decimal("100")
        assert compute_max_drawdown_pct(curve) == expected


class TestSharpeRatio:
    def test_returns_none_with_fewer_than_three_bars(self) -> None:
        assert compute_sharpe_ratio(_curve([100, 101])) is None

    def test_returns_none_for_zero_variance_returns(self) -> None:
        # Perfectly flat equity -> zero std -> undefined Sharpe, not a silent 0.
        assert compute_sharpe_ratio(_curve([100, 100, 100, 100])) is None

    def test_positive_for_a_rising_equity_curve(self) -> None:
        curve = _curve([100, 102, 101, 105, 108])
        sharpe = compute_sharpe_ratio(curve)
        assert sharpe is not None
        assert sharpe > 0

    def test_annualization_scales_by_sqrt_of_bars_per_year(self) -> None:
        curve = _curve([100, 102, 101, 105, 108])
        per_bar = compute_sharpe_ratio(curve)
        annualized = compute_sharpe_ratio(curve, bars_per_year=Decimal("365"))
        assert per_bar is not None and annualized is not None
        # annualized / per_bar should equal sqrt(365) (within Decimal<->float round-trip tolerance)
        ratio = float(annualized) / float(per_bar)
        assert abs(ratio - (365 ** 0.5)) < 1e-6


class TestWinRateAndProfitFactor:
    def test_no_trades_returns_none_not_zero(self) -> None:
        win_rate, profit_factor, num_trades = compute_win_rate_and_profit_factor([])
        assert win_rate is None
        assert profit_factor is None
        assert num_trades == 0

    def test_mixed_wins_and_losses(self) -> None:
        pnls = [Decimal("10"), Decimal("-5"), Decimal("20"), Decimal("-10")]
        win_rate, profit_factor, num_trades = compute_win_rate_and_profit_factor(pnls)
        assert num_trades == 4
        assert win_rate == Decimal("50")
        assert profit_factor == Decimal("30") / Decimal("15")

    def test_no_losses_gives_none_profit_factor_not_infinity(self) -> None:
        win_rate, profit_factor, num_trades = compute_win_rate_and_profit_factor(
            [Decimal("5"), Decimal("10")]
        )
        assert win_rate == Decimal("100")
        assert profit_factor is None

    def test_all_losses(self) -> None:
        win_rate, profit_factor, num_trades = compute_win_rate_and_profit_factor(
            [Decimal("-5"), Decimal("-10")]
        )
        assert win_rate == Decimal("0")
        assert profit_factor == Decimal("0")
