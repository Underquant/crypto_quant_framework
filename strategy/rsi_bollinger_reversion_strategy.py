"""Mean-reversion strategy: RSI oversold/overbought extremes confirmed by Bollinger Bands.

移植自 Freqtrade 官方 ``freqtrade-strategies`` 仓库中两个策略的核心均值回归范式：
``Strategy002.py``（RSI 超卖 + 布林带下轨 + 随机指标/K线形态过滤出场逻辑的组合思路）与
``Bandtastic.py``（RSI / MFI 可选开关 + 多组布林带触发条件的参数化买卖判定结构）。覆盖需求
中"均值回归类（RSI 超买超卖、布林带回归）"的范式要求。

来源 / Source:
    https://github.com/freqtrade/freqtrade-strategies
    (文件: user_data/strategies/Strategy002.py, 作者: Gerald Lonlas;
           user_data/strategies/Bandtastic.py, 作者: Robert Roman)
原始许可证 / Original license:
    仓库根目录 LICENSE 文件为 GNU General Public License v3.0 (GPLv3)：
    https://github.com/freqtrade/freqtrade-strategies/blob/main/LICENSE
    另外，Bandtastic.py 文件头部自行声明 ``__license__ = "MIT"``（作者 Robert Roman）。
    本文件对二者的信号*范式*（而非具体代码）进行重新实现，交付文档中如实注明这两种许可证
    声明均存在于上游仓库，供使用者自行判断再分发时应遵循哪一层授权条款。

本实现为重新实现，非原始代码的直接复制 (from-scratch reimplementation of the mean-reversion
*paradigm*, not a copy of Strategy002.py/Bandtastic.py's source code): 原策略基于 Freqtrade
的 ``IStrategy`` 基类、``talib``/``qtpylib`` 与 pandas DataFrame 指标管线，直接调用交易所
下单；本文件改为实现 ``strategy.interfaces.Strategy`` 契约，仅输出 ``TargetPosition``
（目标仓位），不调用任何交易所 API，所有指标改用 ``strategy/indicators.py`` 中的纯
Python/Decimal 实现。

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
class RsiBollingerReversionStrategy(Strategy):
    """RSI + Bollinger Band mean-reversion strategy (long only).

    本策略仅为经典范式的参考实现，不构成投资建议，历史表现不代表未来结果，务必在回测和
    模拟盘充分验证后再使用。

    Entry logic:
        - RSI is below ``rsi_oversold`` (price momentum is oversold), AND
        - The latest close is below the lower Bollinger Band (price is
          statistically stretched below its rolling mean).
        Both conditions firing together is the classic "RSI confirms what
        the band shows" mean-reversion entry pattern used across both
        source strategies' buy-side logic.

    Exit logic (flatten the position):
        - RSI rises above ``rsi_overbought`` (reversion target reached /
          momentum exhausted), OR
        - The latest close rises above the upper Bollinger Band (price has
          reverted back to -- or through -- the opposite extreme), OR
        - The latest close has dropped more than ``stop_loss_pct`` below the
          position's recorded entry price (hard stop-loss; mean-reversion
          entries can keep trending against the position, so a hard stop is
          essential and is not optional in this reference implementation).

    When neither fires, the strategy reports the current quantity unchanged.

    See ``EmaCrossTrendStrategy`` for why this class keeps its own rolling
    per-symbol close-price buffer instead of expecting a history window from
    ``MarketSnapshot``.
    """

    bb_period: int = 20
    bb_std_dev: Decimal = Decimal("2")
    rsi_period: int = 14
    rsi_oversold: Decimal = Decimal("30")
    rsi_overbought: Decimal = Decimal("70")
    stop_loss_pct: Decimal = Decimal("0.05")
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
        closes = list(history)

        lower, _mid, upper = indicators.bollinger_bands(closes, self.bb_period, self.bb_std_dev)
        rsi = indicators.rsi_series(closes, self.rsi_period)

        current_position = self._find_position(portfolio, symbol_key)
        current_quantity = current_position.quantity if current_position is not None else Decimal(0)

        if lower is None or upper is None or rsi[-1] is None:
            return [TargetPosition(symbol=market.symbol, target_quantity=Decimal(0))]

        latest_rsi = rsi[-1]
        oversold_entry = latest_rsi < self.rsi_oversold and candle.close < lower
        overbought_exit = latest_rsi > self.rsi_overbought or candle.close > upper

        stop_loss_triggered = False
        if current_quantity > 0 and current_position is not None:
            stop_price = current_position.entry_price * (Decimal(1) - self.stop_loss_pct)
            stop_loss_triggered = candle.close <= stop_price

        if current_quantity <= 0 and oversold_entry:
            target_quantity = self._target_quantity_for_weight(
                portfolio, candle.close, symbol_key, self.target_weight
            )
            return [TargetPosition(symbol=market.symbol, target_quantity=target_quantity)]

        if current_quantity > 0 and (overbought_exit or stop_loss_triggered):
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
                name="bb_period",
                value_type="int",
                default=20,
                description="布林带滚动窗口长度（K线根数）。",
                min_value=5,
                max_value=200,
            ),
            StrategyParamSpec(
                name="bb_std_dev",
                value_type="decimal",
                default=Decimal("2"),
                description="布林带标准差倍数（上下轨偏离中轨的倍数）。",
                min_value=Decimal("0.5"),
                max_value=Decimal("5"),
            ),
            StrategyParamSpec(
                name="rsi_period",
                value_type="int",
                default=14,
                description="RSI计算周期。",
                min_value=2,
                max_value=100,
            ),
            StrategyParamSpec(
                name="rsi_oversold",
                value_type="decimal",
                default=Decimal("30"),
                description="RSI超卖阈值，低于此值且收盘价跌破布林带下轨时触发做多入场。",
                min_value=Decimal("1"),
                max_value=Decimal("45"),
            ),
            StrategyParamSpec(
                name="rsi_overbought",
                value_type="decimal",
                default=Decimal("70"),
                description="RSI超买阈值，高于此值时触发平仓出场。",
                min_value=Decimal("55"),
                max_value=Decimal("99"),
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
                default=200,
                description="每个symbol内部保留的K线收盘价滚动窗口长度。",
                min_value=30,
                max_value=5000,
            ),
        ]

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        return {
            "bb_period": self.bb_period,
            "bb_std_dev": self.bb_std_dev,
            "rsi_period": self.rsi_period,
            "rsi_oversold": self.rsi_oversold,
            "rsi_overbought": self.rsi_overbought,
            "stop_loss_pct": self.stop_loss_pct,
            "target_weight": self.target_weight,
            "history_size": self.history_size,
        }

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        int_fields = {"bb_period", "rsi_period", "history_size"}
        decimal_fields = {
            "bb_std_dev",
            "rsi_oversold",
            "rsi_overbought",
            "stop_loss_pct",
            "target_weight",
        }
        for key, value in params.items():
            if key in int_fields:
                setattr(self, key, int(value))
            elif key in decimal_fields:
                setattr(self, key, Decimal(str(value)))
            else:
                raise KeyError(f"unknown strategy parameter {key!r}")
