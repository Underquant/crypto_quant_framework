"""Trend-following strategy: dual-EMA crossover with EMA trend filter and MACD confirmation.

移植自 Freqtrade 官方 ``freqtrade-strategies`` 仓库中 ``Strategy001.py`` 的核心范式
（快/慢 EMA 金叉作为入场触发，叠加一条更长周期 EMA 作为趋势方向过滤），并补充了经典的
MACD 动量确认，覆盖需求中"趋势跟随类（双均线交叉、EMA/MACD 动量确认）"的范式要求。

来源 / Source:
    https://github.com/freqtrade/freqtrade-strategies
    (文件: user_data/strategies/Strategy001.py, 作者: Gerald Lonlas)
原始许可证 / Original license:
    仓库根目录 LICENSE 文件为 GNU General Public License v3.0 (GPLv3)。
    详见 https://github.com/freqtrade/freqtrade-strategies/blob/main/LICENSE

本实现为重新实现，非原始代码的直接复制 (This is a from-scratch reimplementation of the
*paradigm*, not a copy of Strategy001.py's source code): 原策略基于 Freqtrade 的
``IStrategy`` 基类与 pandas DataFrame 指标管线（``populate_indicators`` /
``populate_entry_trend`` / ``populate_exit_trend``），直接调用交易所下单；本文件改为实现
``strategy.interfaces.Strategy`` 契约，仅输出 ``TargetPosition``（目标仓位），不调用任何
交易所 API，所有指标改用 ``strategy/indicators.py`` 中的纯 Python/Decimal 实现，基于
``core.market_data.Candle`` 的滚动历史窗口计算。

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
class EmaCrossTrendStrategy(Strategy):
    """Dual-EMA crossover trend follower with a long-EMA trend filter and MACD confirmation.

    本策略仅为经典范式的参考实现，不构成投资建议，历史表现不代表未来结果，务必在回测和
    模拟盘充分验证后再使用。

    Entry logic (long only; this reference implementation does not short):
        1. The fast EMA crosses *above* the slow EMA on the latest closed candle
           (bullish crossover) -- the core "dual moving average crossover" trigger
           paradigm from Strategy001.py.
        2. AND the close is above the long-period trend-filter EMA (only trade
           in the direction of the larger trend -- this mirrors Strategy001's
           use of EMA100 as a higher-timeframe-style filter).
        3. AND the MACD line is above its signal line (momentum confirmation).

    Exit logic (flatten the position):
        - The fast EMA crosses back below the slow EMA (bearish crossover), OR
        - MACD momentum confirmation is lost (MACD line <= signal line), OR
        - The latest close has dropped more than ``stop_loss_pct`` below the
          position's recorded entry price (hard stop-loss).

    When neither an entry nor an exit condition fires, the strategy reports
    the portfolio's *current* quantity for the symbol as the target, i.e. it
    does not request any change -- this keeps the execution layer from
    churning orders on every tick.

    Because ``strategy.interfaces.MarketSnapshot`` only carries the single
    latest candle (not a history window), this class keeps its own bounded
    rolling buffer of closes per symbol (``_history``), appended to on every
    call. Indicators are then recomputed from that buffer using
    ``strategy/indicators.py``. This is intentionally simple/transparent
    (recomputed from scratch each call) rather than incrementally
    state-tracked, trading a little CPU for much easier-to-audit correctness
    in a reference implementation.
    """

    fast_period: int = 20
    slow_period: int = 50
    trend_filter_period: int = 100
    macd_fast_period: int = 12
    macd_slow_period: int = 26
    macd_signal_period: int = 9
    stop_loss_pct: Decimal = Decimal("0.05")
    target_weight: Decimal = Decimal("1.0")
    history_size: int = 400
    """Max closes retained per symbol. Must be comfortably larger than the
    largest configured period (trend_filter_period, macd_slow_period, etc.)
    plus warm-up margin, or indicators will never produce a signal."""

    _history: dict[str, deque[Decimal]] = field(default_factory=dict, repr=False, compare=False)

    def on_market_data(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[OrderIntent] | list[TargetPosition]:
        candle = market.latest_candle
        if candle is None or not candle.is_closed:
            # No new confirmed bar to act on; nothing to say beyond "hold".
            return self._hold(market, portfolio)

        symbol_key = market.symbol.canonical
        history = self._history.setdefault(symbol_key, deque(maxlen=self.history_size))
        history.append(candle.close)
        closes = list(history)

        fast = indicators.ema_series(closes, self.fast_period)
        slow = indicators.ema_series(closes, self.slow_period)
        trend_filter = indicators.ema_series(closes, self.trend_filter_period)
        macd_line, signal_line, _hist = indicators.macd_series(
            closes, self.macd_fast_period, self.macd_slow_period, self.macd_signal_period
        )

        current_position = self._find_position(portfolio, symbol_key)
        current_quantity = current_position.quantity if current_position is not None else Decimal(0)

        # Not enough history yet for all three signals -> stay flat, conservatively.
        if len(closes) < 2 or fast[-1] is None or slow[-1] is None or fast[-2] is None or slow[-2] is None:
            return [TargetPosition(symbol=market.symbol, target_quantity=Decimal(0))]

        bullish_cross = fast[-2] <= slow[-2] and fast[-1] > slow[-1]
        bearish_cross = fast[-2] >= slow[-2] and fast[-1] < slow[-1]

        trend_ok = trend_filter[-1] is not None and candle.close > trend_filter[-1]
        momentum_ok = (
            macd_line[-1] is not None and signal_line[-1] is not None and macd_line[-1] > signal_line[-1]
        )

        stop_loss_triggered = False
        if current_quantity > 0 and current_position is not None:
            stop_price = current_position.entry_price * (Decimal(1) - self.stop_loss_pct)
            stop_loss_triggered = candle.close <= stop_price

        if current_quantity <= 0 and bullish_cross and trend_ok and momentum_ok:
            target_quantity = self._target_quantity_for_weight(
                portfolio, candle.close, symbol_key, self.target_weight
            )
            return [TargetPosition(symbol=market.symbol, target_quantity=target_quantity)]

        if current_quantity > 0 and (bearish_cross or not momentum_ok or stop_loss_triggered):
            return [TargetPosition(symbol=market.symbol, target_quantity=Decimal(0))]

        return [TargetPosition(symbol=market.symbol, target_quantity=current_quantity)]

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
        equity = cash + position_notional
        target_notional = equity * weight
        return (target_notional / price).quantize(Decimal("0.00000001"))

    # ------------------------------------------------------------------
    # Parameter schema / get / set
    # ------------------------------------------------------------------

    def get_param_schema(self) -> list[StrategyParamSpec]:
        return [
            StrategyParamSpec(
                name="fast_period",
                value_type="int",
                default=20,
                description="快速EMA周期（用于双均线金叉/死叉判断）。",
                min_value=2,
                max_value=200,
            ),
            StrategyParamSpec(
                name="slow_period",
                value_type="int",
                default=50,
                description="慢速EMA周期（用于双均线金叉/死叉判断）。",
                min_value=5,
                max_value=400,
            ),
            StrategyParamSpec(
                name="trend_filter_period",
                value_type="int",
                default=100,
                description="长周期趋势过滤EMA：仅当收盘价位于该EMA之上才允许做多入场。",
                min_value=10,
                max_value=500,
            ),
            StrategyParamSpec(
                name="macd_fast_period",
                value_type="int",
                default=12,
                description="MACD快线EMA周期（动量确认用）。",
                min_value=2,
                max_value=100,
            ),
            StrategyParamSpec(
                name="macd_slow_period",
                value_type="int",
                default=26,
                description="MACD慢线EMA周期（动量确认用）。",
                min_value=5,
                max_value=200,
            ),
            StrategyParamSpec(
                name="macd_signal_period",
                value_type="int",
                default=9,
                description="MACD信号线EMA周期（动量确认用）。",
                min_value=2,
                max_value=100,
            ),
            StrategyParamSpec(
                name="stop_loss_pct",
                value_type="decimal",
                default=Decimal("0.05"),
                description="硬止损比例：收盘价相对持仓入场价回撤超过该比例则强制平仓。",
                min_value=Decimal("0.001"),
                max_value=Decimal("0.5"),
            ),
            StrategyParamSpec(
                name="target_weight",
                value_type="decimal",
                default=Decimal("1.0"),
                description="入场信号触发时，分配给该symbol的组合权益比例（0~1）。",
                min_value=Decimal("0"),
                max_value=Decimal("1"),
            ),
            StrategyParamSpec(
                name="history_size",
                value_type="int",
                default=400,
                description="每个symbol内部保留的K线收盘价滚动窗口长度，须大于所有周期参数之和的量级。",
                min_value=50,
                max_value=5000,
            ),
        ]

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        return {
            "fast_period": self.fast_period,
            "slow_period": self.slow_period,
            "trend_filter_period": self.trend_filter_period,
            "macd_fast_period": self.macd_fast_period,
            "macd_slow_period": self.macd_slow_period,
            "macd_signal_period": self.macd_signal_period,
            "stop_loss_pct": self.stop_loss_pct,
            "target_weight": self.target_weight,
            "history_size": self.history_size,
        }

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        int_fields = {
            "fast_period",
            "slow_period",
            "trend_filter_period",
            "macd_fast_period",
            "macd_slow_period",
            "macd_signal_period",
            "history_size",
        }
        decimal_fields = {"stop_loss_pct", "target_weight"}
        for key, value in params.items():
            if key in int_fields:
                setattr(self, key, int(value))
            elif key in decimal_fields:
                setattr(self, key, Decimal(str(value)))
            else:
                raise KeyError(f"unknown strategy parameter {key!r}")
