"""Improved three-factor cross-sectional crypto strategy (ported from trae demo).

Origin
------
Ported and reworked from ``/Users/wen/Code/trae/三因子加密货币交易策略.py``
(Nautilus Trader / Bybit Demo, 6 linear USDT perpetuals). This is a
**re-implementation** of the factor-ranking idea against this framework's
``Strategy`` interface; it contains no Nautilus/Bybit/ccxt calls and never
touches an exchange.

What was fixed relative to the original
---------------------------------------
1. **Dead beta factor -> real rolling beta with market timing.** The original
   used ``latest_btc_return * 0.3`` as a score term identical for every asset,
   which cancels out in cross-sectional ranking. Here each asset gets an OLS
   beta against BTC over ``lookback_bars`` (shrunk toward 1.0), multiplied by
   BTC's risk-adjusted trend to form a genuine systematic-exposure tilt.
2. **One-second noise -> multi-bar risk-adjusted residual alpha.** The
   original ranked on a single 1-second excess return. Here alpha is the
   information ratio of ``r_i - beta_i * r_btc`` over the whole lookback, so
   signal-to-noise is vastly better and rebalance frequency is decoupled from
   sampling frequency.
3. **Raw market cap -> log market cap, no silent 1e9 default.** Raw market cap
   z-scores are dominated by BTC; the size factor uses ``-zscore(log(mcap))``
   and is automatically disabled (its weight redistributed to alpha) unless at
   least two distinct market caps are configured.
4. **Strict timestamp alignment** via :class:`CrossSectionalHistory`, and
   winsorized z-scores (±3) to cap outlier influence.
5. **Dollar-neutral gross leverage cap + per-symbol cap + damping** instead of
   naive equal long/short normalization, with hysteresis via
   ``rebalance_interval_seconds`` and ``weight_damping`` to cut turnover.
6. **Real stop-loss/take-profit** sourced from ``Position.entry_price`` (the
   original guessed entry price from the first observed mid after a position
   appeared, which is wrong after a restart), plus spot short clamping.
7. **Full parameter schema** so the web dashboard can inspect and edit every
   factor weight and risk bound through the existing preview/confirm flow.

Output contract: ``TargetPosition`` (signed quantity), so ``execution/auto_trader.py``
and the dashboard's risk gate / reconciliation continue to work unchanged.
"""
from __future__ import annotations

import os
import time
from collections.abc import Mapping, Sequence
from decimal import Decimal
from math import log

from core.market_data import OrderBookSnapshot
from core.symbol import MarketType
from strategy.cross_sectional_state import (
    CrossSectionalHistory,
    beta as estimate_beta,
    clamp,
    mean,
    normalize_long_short,
    stdev,
    zscore,
)
from strategy.interfaces import (
    MarketSnapshot,
    OrderIntent,
    PortfolioSnapshot,
    Strategy,
    StrategyParamSpec,
    TargetPosition,
)

DEFAULT_BASES = ("BTC", "ETH", "SOL", "ADA", "XRP", "DOGE")
Q = Decimal("0.00000001")


def _default_universe() -> tuple[str, ...]:
    exchange = os.environ.get("STRATEGY_EXCHANGE", "bybit").strip().lower() or "bybit"
    market_type = os.environ.get("STRATEGY_MARKET_TYPE", "LINEAR_PERPETUAL").strip().upper() or "LINEAR_PERPETUAL"
    return tuple(f"{exchange}:{base}/USDT:{market_type}" for base in DEFAULT_BASES)


def _base_of(symbol_canonical: str) -> str:
    try:
        return symbol_canonical.split(":")[1].split("/")[0].upper()
    except IndexError:
        return symbol_canonical.upper()


class ThreeFactorStrategy(Strategy):
    """Rolling beta + residual alpha + log-size market-neutral factor model."""

    def __init__(
        self,
        symbols: Sequence[str] | None = None,
        *,
        benchmark_symbol: str | None = None,
        market_caps: Mapping[str, float] | None = None,
        w_beta: float = 0.30,
        w_alpha: float = 0.50,
        w_size: float = -0.20,
        lookback_bars: int = 60,
        min_history_bars: int = 20,
        num_longs: int = 3,
        num_shorts: int = 3,
        max_gross_leverage: float = 2.0,
        max_single_weight: float = 0.5,
        rebalance_interval_seconds: float = 300.0,
        weight_damping: float = 0.0,
        stop_loss_pct: float = 0.05,
        take_profit_pct: float = 0.10,
        beta_shrinkage: float = 0.20,
        rebalance_threshold_pct: Decimal = Decimal("0.01"),
    ) -> None:
        self.symbols: tuple[str, ...] = tuple(symbols) if symbols else _default_universe()
        if not self.symbols:
            raise ValueError("ThreeFactorStrategy requires a non-empty universe")
        self.benchmark_symbol = benchmark_symbol or next(
            (s for s in self.symbols if _base_of(s) == "BTC"), self.symbols[0]
        )
        self.market_caps: dict[str, float] = {}
        for k, v in (market_caps or {}).items():
            self.market_caps[k if ":" in k else f"{self.symbols[0].split(':')[0]}:{k}/USDT:{self.symbols[0].split(':')[2]}"] = float(v)
        self.w_beta = float(w_beta)
        self.w_alpha = float(w_alpha)
        self.w_size = float(w_size)
        self.lookback_bars = int(lookback_bars)
        self.min_history_bars = int(min_history_bars)
        self.num_longs = int(num_longs)
        self.num_shorts = int(num_shorts)
        self.max_gross_leverage = float(max_gross_leverage)
        self.max_single_weight = float(max_single_weight)
        self.rebalance_interval_seconds = float(rebalance_interval_seconds)
        self.weight_damping = clamp(float(weight_damping), 0.0, 0.9)
        self.stop_loss_pct = float(stop_loss_pct)
        self.take_profit_pct = float(take_profit_pct)
        self.beta_shrinkage = clamp(float(beta_shrinkage), 0.0, 1.0)
        self.rebalance_threshold_pct = rebalance_threshold_pct

        # Dashboard / auto_trader read ``target_weights`` to discover the universe
        # and display target vs actual positions.
        self.target_weights: dict[str, Decimal] = {s: Decimal("0") for s in self.symbols}
        self._history = CrossSectionalHistory(maxlen=max(self.lookback_bars * 4, 500))
        self._last_bucket: int | None = None
        self._last_scores: dict[str, float] = {}
        self._forced_flat: set[str] = set()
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

        # 1. Hard stop-loss / take-profit from the exchange-reported entry price.
        pos = next((p for p in portfolio.positions if p.symbol.canonical == canonical), None)
        if pos is not None and abs(pos.quantity) > 0 and pos.entry_price > 0:
            sign = 1.0 if pos.quantity > 0 else -1.0
            pnl_ratio = (float(price) / float(pos.entry_price) - 1.0) * sign
            if (self.stop_loss_pct > 0 and pnl_ratio <= -self.stop_loss_pct) or (
                self.take_profit_pct > 0 and pnl_ratio >= self.take_profit_pct
            ):
                self._forced_flat.add(canonical)
                self.target_weights[canonical] = Decimal("0")
                return [TargetPosition(symbol=market.symbol, target_quantity=Decimal("0"))]
        self._forced_flat.discard(canonical)

        # 2. Cross-sectional factor recompute on interval buckets (once per cycle).
        bucket = int(ts_ms / 1000.0 // max(self.rebalance_interval_seconds, 1.0))
        if bucket != self._last_bucket:
            self._last_bucket = bucket
            self._recompute_weights()

        weight = Decimal("0") if canonical in self._forced_flat else self.target_weights.get(canonical, Decimal("0"))
        if market.symbol.market_type == MarketType.SPOT and weight < 0:
            weight = Decimal("0")
        equity = self._estimate_equity(portfolio, canonical, price, market.symbol.market_type)
        target_notional = equity * weight
        target_qty = (target_notional / Decimal(str(price))).quantize(Q) if price > 0 else Decimal("0")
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
            mid = (float(book.bids[0].price) + float(book.asks[0].price)) / 2.0
            return mid, int(book.timestamp.epoch_ms)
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
        market_ret = returns[bench]
        market_vol = stdev(market_ret)
        # Risk-adjusted BTC trend in [-2, 2]; zero when the benchmark has no trend.
        trend = clamp(mean(market_ret[-min(20, len(market_ret)) :]) / max(market_vol, 1e-6), -2.0, 2.0) if market_vol > 1e-9 else 0.0

        z_beta: dict[str, float] = {}
        z_alpha: dict[str, float] = {}
        z_size: dict[str, float] = {}
        for s in self.symbols:
            r = returns[s]
            b = estimate_beta(r, market_ret, shrink_to=1.0, shrink=self.beta_shrinkage)
            residual = [a - b * m for a, m in zip(r, market_ret)]
            res_sd = stdev(residual)
            z_beta[s] = b * trend
            z_alpha[s] = mean(residual) / (res_sd + 1e-6) if res_sd > 1e-9 else 0.0
            mcap = self.market_caps.get(s)
            z_size[s] = -log(mcap) if mcap and mcap > 0 else float("nan")

        z_beta = zscore(z_beta)
        z_alpha = zscore(z_alpha)
        caps = {s: self.market_caps[s] for s in self.symbols if s in self.market_caps and self.market_caps[s] > 0}
        distinct_caps = len({round(v) for v in caps.values()})
        if distinct_caps >= 2 and len(caps) == len(self.symbols):
            z_size = zscore({s: z_size[s] for s in self.symbols})
            size_w = self.w_size
        else:
            # No usable cross-sectional market-cap dispersion: don't invent 1e9
            # defaults; redistribute the size weight onto the alpha factor.
            z_size = {s: 0.0 for s in self.symbols}
            size_w = 0.0

        alpha_w = self.w_alpha + self.w_size - size_w
        scores = {s: self.w_beta * z_beta[s] + alpha_w * z_alpha[s] + size_w * z_size[s] for s in self.symbols}
        raw = normalize_long_short(
            scores,
            num_longs=self.num_longs,
            num_shorts=self.num_shorts,
            max_gross_leverage=self.max_gross_leverage,
            max_single_weight=self.max_single_weight,
        )
        if self.weight_damping > 0:
            prev = {s: float(self.target_weights.get(s, 0)) for s in self.symbols}
            blended = {s: self.weight_damping * prev[s] + (1 - self.weight_damping) * raw.get(s, 0.0) for s in self.symbols}
            gross = sum(abs(v) for v in blended.values())
            if gross > self.max_gross_leverage:
                blended = {s: v * self.max_gross_leverage / gross for s, v in blended.items()}
            raw = {s: v for s, v in blended.items() if abs(v) > 1e-4}

        self._last_scores = scores
        self.target_weights = {s: Decimal(str(round(raw.get(s, 0.0), 8))) for s in self.symbols}
        self._last_reason = "recomputed"

    def has_history(self) -> bool:
        return any(self._history.bar_count(s) > 0 for s in self.symbols)

    def set_target_weights(self, weights: Mapping[str, Decimal | float | str]) -> None:
        """Restore last computed weights (e.g. from SQLite when running stateless)."""
        for s in self.symbols:
            if s in weights:
                self.target_weights[s] = Decimal(str(weights[s]))

    @property
    def last_scores(self) -> dict[str, float]:
        return dict(self._last_scores)

    @property
    def last_reason(self) -> str:
        return self._last_reason

    # ------------------------------------------------------------------
    # Parameter schema (web dashboard preview/confirm)
    # ------------------------------------------------------------------

    def get_param_schema(self) -> list[StrategyParamSpec]:
        specs = [
            StrategyParamSpec("w_beta", "decimal", Decimal("0.30"), "Beta × BTC 趋势项权重（横截面 z-score 后）", Decimal("-3"), Decimal("3")),
            StrategyParamSpec("w_alpha", "decimal", Decimal("0.50"), "残差动量（信息比率）因子权重", Decimal("-3"), Decimal("3")),
            StrategyParamSpec("w_size", "decimal", Decimal("-0.20"), "对数市值因子权重（负值为小市值倾斜；市值不可用时自动并入 w_alpha）", Decimal("-3"), Decimal("3")),
            StrategyParamSpec("lookback_bars", "int", 60, "因子计算的对齐 K 线回看根数", 5, 2000),
            StrategyParamSpec("min_history_bars", "int", 20, "少于该对齐样本数时保持空仓等待", 5, 1000),
            StrategyParamSpec("num_longs", "int", 3, "做多头部数量", 0, 50),
            StrategyParamSpec("num_shorts", "int", 3, "做空尾部数量（spot 市场自动截断为 0）", 0, 50),
            StrategyParamSpec("max_gross_leverage", "decimal", Decimal("2.0"), "多空总名义敞口上限（相对权益），默认美元中性", Decimal("0"), Decimal("10")),
            StrategyParamSpec("max_single_weight", "decimal", Decimal("0.5"), "单币种名义敞口上限（相对权益）", Decimal("0"), Decimal("5")),
            StrategyParamSpec("rebalance_interval_seconds", "decimal", Decimal("300"), "因子重新打分与调仓的最小间隔（秒）", Decimal("1"), Decimal("86400")),
            StrategyParamSpec("weight_damping", "decimal", Decimal("0"), "目标权重相对上期权重的平滑系数（0=不平滑，降低换手可设 0.3~0.7）", Decimal("0"), Decimal("0.9")),
            StrategyParamSpec("beta_shrinkage", "decimal", Decimal("0.20"), "Beta 向 1.0 收缩的比例，抑制短样本噪声", Decimal("0"), Decimal("1")),
            StrategyParamSpec("stop_loss_pct", "decimal", Decimal("0.05"), "相对真实持仓入场价的止损比例（0=关闭）", Decimal("0"), Decimal("1")),
            StrategyParamSpec("take_profit_pct", "decimal", Decimal("0.10"), "相对真实持仓入场价的止盈比例（0=关闭）", Decimal("0"), Decimal("5")),
            StrategyParamSpec("rebalance_threshold_pct", "decimal", Decimal("0.01"), "执行层忽略小于该相对偏离的调仓单", Decimal("0"), Decimal("1")),
        ]
        for s in self.symbols:
            specs.append(
                StrategyParamSpec(
                    name=f"mcap:{s}",
                    value_type="decimal",
                    default=Decimal(str(self.market_caps.get(s, 0))),
                    description=f"{s} 的 circulating market cap (USD)；填 0 表示未提供（少于 2 个不同市值时自动关闭 size 因子）。",
                    min_value=Decimal("0"),
                    max_value=None,
                )
            )
        return specs

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        return {
            "w_beta": Decimal(str(self.w_beta)),
            "w_alpha": Decimal(str(self.w_alpha)),
            "w_size": Decimal(str(self.w_size)),
            "lookback_bars": self.lookback_bars,
            "min_history_bars": self.min_history_bars,
            "num_longs": self.num_longs,
            "num_shorts": self.num_shorts,
            "max_gross_leverage": Decimal(str(self.max_gross_leverage)),
            "max_single_weight": Decimal(str(self.max_single_weight)),
            "rebalance_interval_seconds": Decimal(str(self.rebalance_interval_seconds)),
            "weight_damping": Decimal(str(self.weight_damping)),
            "beta_shrinkage": Decimal(str(self.beta_shrinkage)),
            "stop_loss_pct": Decimal(str(self.stop_loss_pct)),
            "take_profit_pct": Decimal(str(self.take_profit_pct)),
            "rebalance_threshold_pct": self.rebalance_threshold_pct,
            **{f"mcap:{s}": Decimal(str(self.market_caps.get(s, 0))) for s in self.symbols},
        }

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        int_keys = {"lookback_bars", "min_history_bars", "num_longs", "num_shorts"}
        float_keys = {
            "w_beta", "w_alpha", "w_size", "max_gross_leverage", "max_single_weight",
            "rebalance_interval_seconds", "weight_damping", "beta_shrinkage", "stop_loss_pct", "take_profit_pct",
        }
        for key, value in params.items():
            if key.startswith("mcap:"):
                sym = key[5:]
                v = float(value)
                if v > 0:
                    self.market_caps[sym] = v
                else:
                    self.market_caps.pop(sym, None)
            elif key in int_keys:
                setattr(self, key, int(value))
            elif key in float_keys:
                setattr(self, key, float(value))
            elif key == "rebalance_threshold_pct":
                self.rebalance_threshold_pct = Decimal(str(value))
            else:
                raise KeyError(f"unknown strategy parameter {key!r}")
        self._last_bucket = None  # force recompute on next market data
