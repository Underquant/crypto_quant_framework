"""Improved CAPM + mean-variance optimizer strategy (ported from trae notebook).

Origin
------
Ported and reworked from ``/Users/wen/Code/trae/bybit_demo.ipynb``
(ccxt Bybit Demo + PyPortfolioOpt CAPM / Ledoit-Wolf / max-Sharpe or
min-volatility). Re-implemented against this framework's ``Strategy``
interface, reusing the repository's own ``portfolio_optimization`` math
package (``stats.estimate_mean_cov`` + ``qp_backend``). No ccxt / pandas /
pypfopt / exchange calls here.

What was fixed relative to the notebook
---------------------------------------
1. **CAPM expected returns in periodic units.** Annual ``risk_free_rate`` is
   divided by ``periods_per_year`` before entering the optimizer; the notebook
   mixed an annual 4.37% risk-free rate with per-bar expected returns in
   ``max_sharpe(risk_free_rate=...)``. Beta is shrunk toward 1.0 and mu toward
   0 (``mu_shrinkage``) to curb estimation error.
2. **No in-sample window scanning / cherry-picking.** The notebook looped
   ``range(50, 200)`` and picked the window with the highest in-sample expected
   return — textbook overfitting. This strategy uses a single fixed
   ``lookback_bars`` chosen by the operator, plus explicit out-of-sample
   validation responsibility documented in ``strategy/PORTED_STRATEGIES.md``.
3. **Strict timestamp alignment & sample-size guard.** Reuses
   ``CrossSectionalHistory.aligned_returns`` and
   ``portfolio_optimization.stats.validate_sample_size``; refuses to optimize
   (keeps flat/previous weights) instead of silently producing singular
   covariance weights from unaligned/unstacked NaNs.
4. **Explicit leverage / concentration / net-exposure / turnover controls.**
   Notebook ``weight_bounds=(-1, 1)`` with 30 assets allowed unbounded gross
   exposure and no turnover penalty. Here post-processing enforces
   ``max_single_weight``, ``net_exposure_target`` (0 = dollar neutral),
   ``max_gross_leverage``, ``weight_damping`` and ``min_weight_drift``.
5. **Correct periodic risk-free conversion, covariance shrinkage** via the
   existing ``portfolio_optimization`` package (auto Ledoit-Wolf-style
   shrinkage + positive-definiteness check).
6. **No hardcoded keys/proxies, no naked order placement.** Only emits
   ``TargetPosition``; execution, risk gate and reconciliation stay in the
   framework's own layers.

Output contract: ``TargetPosition`` (signed quantity), spot shorts clamped to 0.
"""
from __future__ import annotations

import time
from collections.abc import Mapping, Sequence
from decimal import Decimal

import numpy as np

from core.market_data import OrderBookSnapshot
from core.symbol import MarketType
from portfolio_optimization import qp_backend, stats
from portfolio_optimization.types import CandidateSeries
from strategy.cross_sectional_state import CrossSectionalHistory, beta as estimate_beta, clamp, mean
from strategy.interfaces import (
    MarketSnapshot,
    OrderIntent,
    PortfolioSnapshot,
    Strategy,
    StrategyParamSpec,
    TargetPosition,
)
from strategy.three_factor_strategy import _base_of, _default_universe

Q = Decimal("0.00000001")
METHODS = ("max_sharpe", "min_variance")


class CapmOptimizerStrategy(Strategy):
    """Long/short CAPM + shrunk covariance mean-variance portfolio strategy."""

    def __init__(
        self,
        symbols: Sequence[str] | None = None,
        *,
        method: str = "min_variance",
        benchmark_symbol: str | None = None,
        lookback_bars: int = 120,
        min_history_bars: int = 60,
        periods_per_year: float = 24 * 365,
        risk_free_rate: float = 0.04,
        beta_shrinkage: float = 0.30,
        mu_shrinkage: float = 0.50,
        covariance_shrinkage: float | None = None,
        max_gross_leverage: float = 1.0,
        gross_utilization: float = 1.0,
        max_single_weight: float = 0.25,
        net_exposure_target: float = 0.0,
        rebalance_interval_seconds: float = 3600.0,
        weight_damping: float = 0.5,
        min_weight_drift: float = 0.01,
        stop_loss_pct: float = 0.0,
        rebalance_threshold_pct: Decimal = Decimal("0.01"),
    ) -> None:
        self.symbols: tuple[str, ...] = tuple(symbols) if symbols else _default_universe()
        if not self.symbols:
            raise ValueError("CapmOptimizerStrategy requires a non-empty universe")
        if method not in METHODS:
            raise ValueError(f"unknown optimization method {method!r}; expected one of {METHODS}")
        self.method = method
        self.benchmark_symbol = benchmark_symbol or next(
            (s for s in self.symbols if _base_of(s) == "BTC"), self.symbols[0]
        )
        self.lookback_bars = int(lookback_bars)
        self.min_history_bars = int(min_history_bars)
        self.periods_per_year = float(periods_per_year)
        self.risk_free_rate = float(risk_free_rate)
        self.beta_shrinkage = clamp(float(beta_shrinkage), 0.0, 1.0)
        self.mu_shrinkage = clamp(float(mu_shrinkage), 0.0, 1.0)
        self.covariance_shrinkage = covariance_shrinkage
        self.max_gross_leverage = float(max_gross_leverage)
        self.gross_utilization = clamp(float(gross_utilization), 0.0, 1.0)
        self.max_single_weight = float(max_single_weight)
        self.net_exposure_target = float(net_exposure_target)
        self.rebalance_interval_seconds = float(rebalance_interval_seconds)
        self.weight_damping = clamp(float(weight_damping), 0.0, 0.9)
        self.min_weight_drift = float(min_weight_drift)
        self.stop_loss_pct = float(stop_loss_pct)
        self.rebalance_threshold_pct = rebalance_threshold_pct

        self.target_weights: dict[str, Decimal] = {s: Decimal("0") for s in self.symbols}
        self._history = CrossSectionalHistory(maxlen=max(self.lookback_bars * 4, 500))
        self._last_bucket: int | None = None
        self._last_diagnostics: dict = {}
        self._last_warnings: list[str] = []
        self._last_reason = "insufficient_history"

    # ------------------------------------------------------------------
    # Core decision
    # ------------------------------------------------------------------

    def on_market_data(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[OrderIntent] | list[TargetPosition]:
        canonical = market.symbol.canonical
        price, ts_ms = self._extract_price_time(market)
        if price is None or price <= 0:
            return [TargetPosition(symbol=market.symbol, target_quantity=Decimal("0"))]
        self._history.update(canonical, ts_ms, price)

        pos = next((p for p in portfolio.positions if p.symbol.canonical == canonical), None)
        if (
            self.stop_loss_pct > 0
            and pos is not None
            and abs(pos.quantity) > 0
            and pos.entry_price > 0
        ):
            sign = 1.0 if pos.quantity > 0 else -1.0
            pnl_ratio = (float(price) / float(pos.entry_price) - 1.0) * sign
            if pnl_ratio <= -self.stop_loss_pct:
                self.target_weights[canonical] = Decimal("0")
                return [TargetPosition(symbol=market.symbol, target_quantity=Decimal("0"))]

        bucket = int(ts_ms / 1000.0 // max(self.rebalance_interval_seconds, 1.0))
        if bucket != self._last_bucket:
            self._last_bucket = bucket
            self._recompute_weights()

        weight = self.target_weights.get(canonical, Decimal("0"))
        if market.symbol.market_type == MarketType.SPOT and weight < 0:
            weight = Decimal("0")
        equity = self._estimate_equity(portfolio, canonical, price, market.symbol.market_type)
        target_qty = ((equity * weight) / Decimal(str(price))).quantize(Q) if price > 0 else Decimal("0")
        return [TargetPosition(symbol=market.symbol, target_quantity=target_qty)]

    @staticmethod
    def _extract_price_time(market: MarketSnapshot) -> tuple[float | None, int]:
        now_ms = int(time.time() * 1000)
        if market.latest_tick is not None and market.latest_tick.price > 0:
            return float(market.latest_tick.price), int(market.latest_tick.timestamp.epoch_ms)
        if market.latest_candle is not None and market.latest_candle.close > 0:
            return float(market.latest_candle.close), int(market.latest_candle.close_time.epoch_ms)
        book: OrderBookSnapshot | None = market.latest_orderbook
        if book is not None and book.bids and book.asks:
            return (float(book.bids[0].price) + float(book.asks[0].price)) / 2.0, int(book.timestamp.epoch_ms)
        return None, now_ms

    @staticmethod
    def _estimate_equity(portfolio: PortfolioSnapshot, canonical: str, price: float, market_type: MarketType) -> Decimal:
        cash = sum((b.total for b in portfolio.balances), Decimal("0"))
        if market_type == MarketType.SPOT:
            mark = sum(
                (p.quantity * (Decimal(str(price)) if p.symbol.canonical == canonical else p.entry_price) for p in portfolio.positions),
                Decimal("0"),
            )
            return cash + mark
        return cash + sum((p.unrealized_pnl for p in portfolio.positions), Decimal("0"))

    # ------------------------------------------------------------------
    # CAPM + optimizer
    # ------------------------------------------------------------------

    def _recompute_weights(self) -> None:
        ts, returns = self._history.aligned_returns(self.symbols, self.lookback_bars)
        bench = self.benchmark_symbol
        if (
            len(ts) < self.min_history_bars
            or bench not in returns
            or any(len(returns.get(s, ())) < len(ts) for s in self.symbols)
        ):
            self._last_reason = "insufficient_history"
            return

        candidates = [CandidateSeries(id=s, returns=returns[s]) for s in self.symbols]
        warnings: list[str] = []
        try:
            aligned = stats.align_returns(candidates)
            _sample_mean, cov, shrinkage = stats.estimate_mean_cov(
                aligned, warnings, shrinkage_intensity=self.covariance_shrinkage
            )
            # CAPM: E[r_i] = rf_p + beta_i * (E[r_m] - rf_p), all in periodic units.
            rf_p = self.risk_free_rate / max(self.periods_per_year, 1.0)
            market_ret = returns[bench]
            market_mean = mean(market_ret)
            capm_mu = np.array(
                [
                    rf_p + estimate_beta(returns[s], market_ret, shrink_to=1.0, shrink=self.beta_shrinkage)
                    * (market_mean - rf_p)
                    for s in self.symbols
                ],
                dtype=float,
            )
            mu = (1.0 - self.mu_shrinkage) * capm_mu
            if self.method == "max_sharpe":
                w_raw, diag = qp_backend.solve_max_sharpe(mu, cov, risk_free=rf_p, long_only=False, max_weight=None, total=1.0)
            else:
                w_raw, diag = qp_backend.solve_min_variance(cov, long_only=False, max_weight=None, total=1.0)
            if not np.all(np.isfinite(w_raw)):
                raise ValueError("optimizer produced non-finite weights")
        except (ValueError, np.linalg.LinAlgError, stats.InsufficientDataError) as exc:
            self._last_reason = f"optimizer_unavailable: {exc}"
            self._last_warnings = [str(exc)]
            return

        w = self._apply_constraints(w_raw)
        prev = {s: float(self.target_weights.get(s, 0)) for s in self.symbols}
        drift = sum(abs(w.get(s, 0.0) - prev[s]) for s in self.symbols)
        if drift < self.min_weight_drift and any(abs(v) > 0 for v in prev.values()):
            self._last_reason = "drift_below_threshold"
            return
        if self.weight_damping > 0:
            blended = {s: self.weight_damping * prev[s] + (1 - self.weight_damping) * w.get(s, 0.0) for s in self.symbols}
            w = self._apply_constraints_dict(blended)

        self.target_weights = {s: Decimal(str(round(w.get(s, 0.0), 8))) for s in self.symbols}
        self._last_diagnostics = {
            **diag,
            "shrinkage_intensity": shrinkage,
            "n_obs": aligned.n_obs,
            "n_assets": aligned.n_assets,
            "weight_drift_l1": drift,
            "risk_free_periodic": rf_p,
        }
        self._last_warnings = warnings
        self._last_reason = "recomputed"

    def _apply_constraints(self, w_raw: np.ndarray) -> dict[str, float]:
        return self._apply_constraints_dict({s: float(w_raw[i]) for i, s in enumerate(self.symbols)})

    def _apply_constraints_dict(self, weights: dict[str, float]) -> dict[str, float]:
        """Clip per-symbol weight, hit net exposure target, enforce gross cap."""
        n = len(self.symbols)
        cap = max(self.max_single_weight, 0.0)
        net_target = clamp(self.net_exposure_target, -1.0, 1.0)
        w = {s: clamp(weights.get(s, 0.0), -cap, cap) for s in self.symbols}
        for _ in range(3):
            excess = (sum(w.values()) - net_target) / n
            w = {s: clamp(w[s] - excess, -cap, cap) for s in self.symbols}
        # Scale the raw optimizer direction to the desired gross deployment
        # (min-variance unconstrained weights can be arbitrarily small in scale),
        # then re-check net exposure and single-name caps.
        target_gross = self.max_gross_leverage * self.gross_utilization
        if target_gross > 0 and sum(abs(v) for v in w.values()) > 1e-9:
            for _ in range(4):
                scale = target_gross / max(sum(abs(v) for v in w.values()), 1e-12)
                w = {s: clamp(v * scale, -cap, cap) for s, v in w.items()}
                excess = (sum(w.values()) - net_target) / n
                w = {s: clamp(w[s] - excess, -cap, cap) for s, v in w.items()}
        gross = sum(abs(v) for v in w.values())
        if gross > self.max_gross_leverage > 0:
            scale = self.max_gross_leverage / gross
            w = {s: v * scale for s, v in w.items()}
        return {s: v for s, v in w.items() if abs(v) > 1e-5}

    def has_history(self) -> bool:
        return any(self._history.bar_count(s) > 0 for s in self.symbols)

    def set_target_weights(self, weights: Mapping[str, Decimal | float | str]) -> None:
        """Restore last computed weights (e.g. from SQLite when running stateless)."""
        for s in self.symbols:
            if s in weights:
                self.target_weights[s] = Decimal(str(weights[s]))

    @property
    def last_diagnostics(self) -> dict:
        return dict(self._last_diagnostics)

    @property
    def last_warnings(self) -> list[str]:
        return list(self._last_warnings)

    @property
    def last_reason(self) -> str:
        return self._last_reason

    # ------------------------------------------------------------------
    # Parameter schema
    # ------------------------------------------------------------------

    def get_param_schema(self) -> list[StrategyParamSpec]:
        return [
            StrategyParamSpec("method", "str", "min_variance", "优化目标：min_variance（最小方差，不依赖预期收益）或 max_sharpe（CAPM 最大夏普）"),
            StrategyParamSpec("lookback_bars", "int", 120, "优化使用的对齐 K 线回看根数", 20, 2000),
            StrategyParamSpec("min_history_bars", "int", 60, "最少对齐样本数（需大于币种数，否则协方差不可逆）", 10, 1000),
            StrategyParamSpec("periods_per_year", "decimal", Decimal("8760"), "每年 K 线根数（1h=8760，1d=365），用于把年化无风险利率换算为单期利率", Decimal("1"), Decimal("525600")),
            StrategyParamSpec("risk_free_rate", "decimal", Decimal("0.04"), "年化无风险利率（自动除以 periods_per_year）", Decimal("0"), Decimal("0.5")),
            StrategyParamSpec("beta_shrinkage", "decimal", Decimal("0.30"), "CAPM beta 向 1.0 收缩比例", Decimal("0"), Decimal("1")),
            StrategyParamSpec("mu_shrinkage", "decimal", Decimal("0.50"), "CAPM 预期收益向 0 收缩比例（抑制均值估计误差）", Decimal("0"), Decimal("1")),
            StrategyParamSpec("max_gross_leverage", "decimal", Decimal("1.0"), "多空总名义敞口上限（相对权益）", Decimal("0"), Decimal("10")),
            StrategyParamSpec("gross_utilization", "decimal", Decimal("1.0"), "目标总敞口占 max_gross_leverage 的比例（1=用满上限）", Decimal("0"), Decimal("1")),
            StrategyParamSpec("max_single_weight", "decimal", Decimal("0.25"), "单币种名义敞口上限（相对权益）", Decimal("0"), Decimal("5")),
            StrategyParamSpec("net_exposure_target", "decimal", Decimal("0"), "净敞口目标（0=美元中性，1=全额净多）", Decimal("-1"), Decimal("1")),
            StrategyParamSpec("rebalance_interval_seconds", "decimal", Decimal("3600"), "组合优化与调仓的最小间隔（秒）", Decimal("1"), Decimal("86400")),
            StrategyParamSpec("weight_damping", "decimal", Decimal("0.5"), "相对上期目标权重的平滑系数（抑制换手）", Decimal("0"), Decimal("0.9")),
            StrategyParamSpec("min_weight_drift", "decimal", Decimal("0.01"), "权重 L1 变化低于该阈值时跳过调仓", Decimal("0"), Decimal("2")),
            StrategyParamSpec("stop_loss_pct", "decimal", Decimal("0"), "相对真实持仓入场价的单币止损比例（0=关闭，由风控层统一管理）", Decimal("0"), Decimal("1")),
            StrategyParamSpec("rebalance_threshold_pct", "decimal", Decimal("0.01"), "执行层忽略小于该相对偏离的调仓单", Decimal("0"), Decimal("1")),
        ]

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        return {
            "method": self.method,
            "lookback_bars": self.lookback_bars,
            "min_history_bars": self.min_history_bars,
            "periods_per_year": Decimal(str(self.periods_per_year)),
            "risk_free_rate": Decimal(str(self.risk_free_rate)),
            "beta_shrinkage": Decimal(str(self.beta_shrinkage)),
            "mu_shrinkage": Decimal(str(self.mu_shrinkage)),
            "max_gross_leverage": Decimal(str(self.max_gross_leverage)),
            "gross_utilization": Decimal(str(self.gross_utilization)),
            "max_single_weight": Decimal(str(self.max_single_weight)),
            "net_exposure_target": Decimal(str(self.net_exposure_target)),
            "rebalance_interval_seconds": Decimal(str(self.rebalance_interval_seconds)),
            "weight_damping": Decimal(str(self.weight_damping)),
            "min_weight_drift": Decimal(str(self.min_weight_drift)),
            "stop_loss_pct": Decimal(str(self.stop_loss_pct)),
            "rebalance_threshold_pct": self.rebalance_threshold_pct,
        }

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        int_keys = {"lookback_bars", "min_history_bars"}
        float_keys = {
            "periods_per_year", "risk_free_rate", "beta_shrinkage", "mu_shrinkage",
            "max_gross_leverage", "gross_utilization", "max_single_weight", "net_exposure_target",
            "rebalance_interval_seconds", "weight_damping", "min_weight_drift", "stop_loss_pct",
        }
        for key, value in params.items():
            if key == "method":
                if str(value) not in METHODS:
                    raise ValueError(f"unknown optimization method {value!r}")
                self.method = str(value)
            elif key in int_keys:
                setattr(self, key, int(value))
            elif key in float_keys:
                setattr(self, key, float(value))
            elif key == "rebalance_threshold_pct":
                self.rebalance_threshold_pct = Decimal(str(value))
            else:
                raise KeyError(f"unknown strategy parameter {key!r}")
        self._last_bucket = None
