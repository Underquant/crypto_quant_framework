"""Momentum-rotation strategy: cross-sectional relative-strength ranking across a universe.

移植自社区 Freqtrade 策略仓库 ``Bederf/leah-freqtrade-strategies`` 中
``LeahClock4_A2.py``（"Dual Momentum + BTC Benchmark Fallback"）所代表的动量轮动范式：
在一组交易对（universe）里，按过去N根K线的涨跌幅对各资产排名，只持有排名靠前的若干个
（Top-N），并叠加一个"绝对动量"过滤（动量必须为正/高于阈值才允许入选），未达标的名额则
回落（fallback）到一个基准资产（如 BTC），覆盖需求中"动量轮动类（多资产相对强弱排名轮动）"
的可选范式要求。

来源 / Source:
    https://github.com/Bederf/leah-freqtrade-strategies
    (文件: strategies/LeahClock4_A2.py, "Dual Momentum + BTC Benchmark Fallback" 范式)
原始许可证 / Original license:
    仓库根目录 LICENSE 文件为 MIT License (Copyright (c) Pieter)。
    https://github.com/Bederf/leah-freqtrade-strategies/blob/main/LICENSE

本实现为重新实现，非原始代码的直接复制 (from-scratch reimplementation of the
cross-sectional-momentum-rotation *paradigm*, not a copy of LeahClock4_A2.py's source
code): 原策略基于 Freqtrade 的 ``IStrategy`` 基类与多信息对（informative pairs）/pandas
管线，直接调用交易所下单；本文件改为实现 ``strategy.interfaces.Strategy`` 契约，仅输出
``TargetPosition``（目标仓位），不调用任何交易所 API。原仓库 README 中列出的历史回测收益
率/夏普比率等数字属于作者自测结果，存在过拟合与数据窥探偏差风险，本文件及交付文档不采信、
不引用、不宣传其中任何具体收益数字。

免责声明 / Disclaimer:
    本策略仅为经典范式的参考实现，不构成投资建议，历史表现不代表未来结果，务必在回测和
    模拟盘充分验证后再使用。
"""
from __future__ import annotations

from collections import deque
from dataclasses import dataclass, field
from decimal import Decimal

from strategy import indicators
from strategy.interfaces import (
    MarketSnapshot,
    OrderIntent,
    PortfolioSnapshot,
    Strategy,
    StrategyParamSpec,
    TargetPosition,
)


@dataclass
class MomentumRotationStrategy(Strategy):
    """Cross-sectional momentum rotation across a universe of symbols (long only).

    本策略仅为经典范式的参考实现，不构成投资建议，历史表现不代表未来结果，务必在回测和
    模拟盘充分验证后再使用。

    Mechanics, evaluated fresh on every call:
        1. Maintain a rolling per-symbol close-price history for every
           symbol this strategy instance has ever seen a candle for (the
           "universe" is discovered dynamically from the market data stream,
           not pre-declared).
        2. For each symbol with enough history, compute its momentum score
           as the simple percentage change over ``lookback_period`` bars.
        3. Rank all symbols by momentum score, descending, and take the
           top ``top_n``.
        4. Absolute-momentum filter: a ranked symbol only "qualifies" for a
           slot if its momentum score is above ``min_momentum_pct``. This is
           the "dual momentum" idea -- relative strength (the ranking) AND
           absolute strength (a positive/above-threshold floor) both have to
           hold, so the strategy does not force money into the "least bad"
           asset during a universal downturn.
        5. Benchmark fallback: if ``benchmark_symbol_canonical`` is set and a
           slot's original candidate does not qualify, that slot's weight is
           redirected to the benchmark symbol instead (if the benchmark
           itself qualifies under the same absolute filter), rather than
           sitting in cash. If the benchmark does not qualify either, the
           slot's weight is simply not allocated (stays as uninvested cash).
        6. Total ``target_weight`` is split evenly across the ``top_n``
           slots. A symbol can win more than one slot's worth of weight if
           it is both independently ranked in the top N and also receives
           fallback weight from other slots.

    Because this strategy inherently reasons about *multiple* symbols but
    ``on_market_data`` is invoked with a single-symbol ``MarketSnapshot``,
    each call: (a) updates the internal history for ``market.symbol``, then
    (b) recomputes the full ranking across every symbol currently tracked,
    then (c) returns the resulting target position for *only* the symbol
    this call concerns -- the caller is expected to drive each tracked
    symbol through its own ``on_market_data`` call per bar, same as any
    other strategy here.

    Equity is estimated the same simplified way as ``TargetWeightStrategy``
    in this package: cash balances, plus every open position valued at its
    own entry price except the current symbol's position, which is valued
    at the current close. This is a reference-implementation approximation,
    not a production mark-to-market engine -- see the module/class
    docstrings of ``TargetWeightStrategy`` for the same caveat.
    """

    lookback_period: int = 30
    top_n: int = 3
    min_momentum_pct: Decimal = Decimal("0")
    benchmark_symbol_canonical: str = ""
    """Optional fallback symbol's canonical key (e.g. ``'binance:BTC/USDT:SPOT'``).
    Empty string disables the benchmark-fallback behaviour."""
    target_weight: Decimal = Decimal("1.0")
    history_size: int = 200

    _history: dict[str, deque[Decimal]] = field(default_factory=dict, repr=False, compare=False)

    def on_market_data(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[OrderIntent] | list[TargetPosition]:
        candle = market.latest_candle
        if candle is None or not candle.is_closed:
            return self._hold(market, portfolio)

        symbol_key = market.symbol.canonical
        history = self._history.setdefault(symbol_key, deque(maxlen=self.history_size))
        history.append(candle.close)

        weights = self._compute_weights()
        weight_for_this_symbol = weights.get(symbol_key, Decimal(0))

        target_quantity = self._target_quantity_for_weight(
            portfolio, candle.close, symbol_key, weight_for_this_symbol
        )
        return [TargetPosition(symbol=market.symbol, target_quantity=target_quantity)]

    # ------------------------------------------------------------------
    # Ranking / weighting
    # ------------------------------------------------------------------

    def _compute_weights(self) -> dict[str, Decimal]:
        """Rank every tracked symbol by momentum and return {symbol_canonical: weight}."""
        scores: dict[str, Decimal] = {}
        for symbol_key, history in self._history.items():
            score = indicators.pct_change(list(history), self.lookback_period)
            if score is not None:
                scores[symbol_key] = score

        if not scores or self.top_n <= 0:
            return {}

        ranked = sorted(scores.items(), key=lambda kv: kv[1], reverse=True)
        top_candidates = ranked[: self.top_n]

        slot_weight = self.target_weight / Decimal(self.top_n)
        weights: dict[str, Decimal] = {}
        benchmark_score = scores.get(self.benchmark_symbol_canonical)
        benchmark_qualifies = (
            bool(self.benchmark_symbol_canonical)
            and benchmark_score is not None
            and benchmark_score >= self.min_momentum_pct
        )

        for symbol_key, score in top_candidates:
            if score >= self.min_momentum_pct:
                weights[symbol_key] = weights.get(symbol_key, Decimal(0)) + slot_weight
            elif benchmark_qualifies:
                weights[self.benchmark_symbol_canonical] = (
                    weights.get(self.benchmark_symbol_canonical, Decimal(0)) + slot_weight
                )
            # else: slot stays unallocated (cash).

        return weights

    # ------------------------------------------------------------------
    # Helpers
    # ------------------------------------------------------------------

    def _hold(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[TargetPosition]:
        position = self._find_position(portfolio, market.symbol.canonical)
        quantity = position.quantity if position is not None else Decimal(0)
        return [TargetPosition(symbol=market.symbol, target_quantity=quantity)]

    @staticmethod
    def _find_position(portfolio: PortfolioSnapshot, symbol_canonical: str):
        for pos in portfolio.positions:
            if pos.symbol.canonical == symbol_canonical:
                return pos
        return None

    @staticmethod
    def _target_quantity_for_weight(
        portfolio: PortfolioSnapshot, price: Decimal, symbol_canonical: str, weight: Decimal
    ) -> Decimal:
        if price <= 0:
            return Decimal(0)
        cash = sum((b.total for b in portfolio.balances), Decimal(0))
        position_notional = Decimal(0)
        for pos in portfolio.positions:
            if pos.symbol.canonical == symbol_canonical:
                position_notional += pos.quantity * price
            else:
                position_notional += pos.quantity * pos.entry_price
        equity = cash + position_notional
        target_notional = equity * weight
        return (target_notional / price).quantize(Decimal("0.00000001"))

    # ------------------------------------------------------------------
    # Parameter schema / get / set
    # ------------------------------------------------------------------

    def get_param_schema(self) -> list[StrategyParamSpec]:
        return [
            StrategyParamSpec(
                name="lookback_period",
                value_type="int",
                default=30,
                description="动量评分的回看K线根数（例如30根K线涨跌幅）。",
                min_value=5,
                max_value=500,
            ),
            StrategyParamSpec(
                name="top_n",
                value_type="int",
                default=3,
                description="按动量排名选取并持有的资产数量。",
                min_value=1,
                max_value=20,
            ),
            StrategyParamSpec(
                name="min_momentum_pct",
                value_type="decimal",
                default=Decimal("0"),
                description="绝对动量过滤阈值：排名靠前的资产动量得分必须不低于该值才允许入选"
                "（0表示要求涨幅为正；负值更宽松，正值更严格）。",
                min_value=Decimal("-1"),
                max_value=Decimal("1"),
            ),
            StrategyParamSpec(
                name="benchmark_symbol_canonical",
                value_type="str",
                default="",
                description="基准回落资产的canonical symbol key（如 'binance:BTC/USDT:SPOT'）。"
                "留空则禁用基准回落，未达标名额直接空仓。",
            ),
            StrategyParamSpec(
                name="target_weight",
                value_type="decimal",
                default=Decimal("1.0"),
                description="分配给整个轮动篮子（top_n个名额总和）的组合权益比例（0~1）。",
                min_value=Decimal("0"),
                max_value=Decimal("1"),
            ),
            StrategyParamSpec(
                name="history_size",
                value_type="int",
                default=200,
                description="每个symbol内部保留的K线收盘价滚动窗口长度。",
                min_value=30,
                max_value=5000,
            ),
        ]

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        return {
            "lookback_period": self.lookback_period,
            "top_n": self.top_n,
            "min_momentum_pct": self.min_momentum_pct,
            "benchmark_symbol_canonical": self.benchmark_symbol_canonical,
            "target_weight": self.target_weight,
            "history_size": self.history_size,
        }

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        int_fields = {"lookback_period", "top_n", "history_size"}
        decimal_fields = {"min_momentum_pct", "target_weight"}
        for key, value in params.items():
            if key in int_fields:
                setattr(self, key, int(value))
            elif key in decimal_fields:
                setattr(self, key, Decimal(str(value)))
            elif key == "benchmark_symbol_canonical":
                setattr(self, key, str(value))
            else:
                raise KeyError(f"unknown strategy parameter {key!r}")
