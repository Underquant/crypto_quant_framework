"""The backtest execution loop: replays historical candles through a
``strategy.interfaces.Strategy`` exactly the way live/paper trading would, subject to
the same risk-gate contract, then simulates a fill (cost model applied) and updates a
simulated account instead of calling a real/mock exchange adapter.

This is the delivery's answer to "the same strategy can run in backtest and paper
trading": the strategy only ever sees ``strategy.interfaces.MarketSnapshot`` /
``PortfolioSnapshot`` and only ever returns ``TargetPosition``/``OrderIntent`` --
identical to what ``exchange_interface.mock_adapter``-backed paper trading and
``execution.order_executor.SqliteOrderExecutor``-backed live trading feed it. Nothing
in ``strategy/`` needs to know which runtime it is in. See ``backtest/README.md`` for
the full design, the cost-model assumptions baked in here, and known limitations
before treating this engine's output as anything more than a rough estimate.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal
from typing import Iterable

from core.balance import Balance
from core.contract import ContractSpec
from core.market_data import Candle
from core.order import Order, OrderSide, OrderType
from core.position import Position, PositionSide
from core.symbol import Symbol
from core.timestamp import Timestamp
from execution.target_position import target_position_to_intent
from risk.dashboard_risk_gate import DashboardRiskLimits
from strategy.interfaces import MarketSnapshot, OrderIntent, PortfolioSnapshot, Strategy, TargetPosition

from backtest.cost_model import CostModel, FundingSimulator, compute_funding_payment
from backtest.data_replay import MultiSymbolEvent
from backtest.metrics import BacktestMetrics, compute_metrics
from backtest.risk_adapter import BacktestRiskApprover


@dataclass
class BacktestConfig:
    """Tunables for one :meth:`BacktestEngine.run` call.

    Defaults are deliberately conservative placeholders, not a recommendation --
    always set ``cost_model``/``risk_limits`` explicitly from numbers you can justify
    (a real fee tier, a real risk appetite) before drawing any conclusion from the
    result.
    """

    exchange: str
    initial_cash: Decimal = Decimal("100000")
    quote_asset: str = "USDT"
    cost_model: CostModel = field(default_factory=CostModel)
    funding_enabled: bool = True
    funding_simulator: FundingSimulator = field(default_factory=FundingSimulator)
    risk_limits: DashboardRiskLimits = field(default_factory=DashboardRiskLimits)
    min_delta_quantity: Decimal = Decimal("0")
    """Dust threshold below which a TargetPosition's implied delta is not traded at
    all -- mirrors execution.target_position.target_position_to_intent's own
    ``min_delta_quantity`` parameter."""
    bars_per_year: Decimal | None = None
    """Passed through to backtest.metrics.compute_sharpe_ratio for annualization --
    set this to match the actual bar interval replayed (e.g. Decimal(365*24) for 1h
    bars), or leave None to report a per-bar (non-annualized) Sharpe ratio."""


@dataclass(frozen=True, slots=True)
class BacktestFill:
    """One simulated execution event: a trade fill, a funding settlement, or a
    rejected/unfilled order intent (kept in the log for auditability rather than
    silently dropped)."""

    timestamp: Timestamp
    symbol_canonical: str
    side: OrderSide | None
    quantity: Decimal
    price: Decimal
    fee: Decimal
    realized_pnl: Decimal
    is_maker: bool
    is_funding: bool = False
    rejected: bool = False
    rejection_reason: str | None = None


@dataclass
class _PositionState:
    quantity: Decimal = Decimal("0")
    entry_price: Decimal = Decimal("0")
    realized_pnl: Decimal = Decimal("0")
    multiplier: Decimal = Decimal("1")
    """Contract multiplier (perpetual ``contract_multiplier``; 1 for spot): notional
    per unit of quantity is ``quantity * price * multiplier``."""


def _contract_multiplier(spec: ContractSpec) -> Decimal:
    return spec.perpetual.contract_multiplier if spec.perpetual is not None else Decimal("1")


@dataclass
class _Account:
    cash: Decimal


@dataclass
class BacktestResult:
    equity_curve: list[tuple[Timestamp, Decimal]]
    fills: list[BacktestFill]
    final_cash: Decimal
    final_positions: dict[str, Position]
    metrics: BacktestMetrics
    warnings: list[str] = field(default_factory=list)


def _apply_fill_to_position(
    pos: _PositionState, signed_delta: Decimal, fill_price: Decimal, multiplier: Decimal = Decimal("1")
) -> Decimal:
    """Update ``pos`` in place for a fill of ``signed_delta`` (positive = bought,
    negative = sold) at ``fill_price``. Returns the realized PnL released by this fill
    (0 if the fill only opened or added to a position in the same direction).
    Realized PnL is scaled by ``multiplier`` (the contract multiplier).

    Handles three cases:
      * Flat or same-direction add: new weighted-average entry price, no PnL realized.
      * Partial/ full reduce (opposite direction, |delta| <= |position|): realize PnL
        on the closed quantity at the existing entry price; remaining position keeps
        its original entry price (reducing a position does not change its cost basis).
      * Flip (opposite direction, |delta| > |position|): realize PnL on the entire
        existing position, then open a new position in the new direction sized at the
        remainder, priced at this fill's price.
    """
    if signed_delta == 0:
        return Decimal("0")

    if pos.quantity == 0 or (pos.quantity > 0) == (signed_delta > 0):
        new_qty = pos.quantity + signed_delta
        if pos.quantity == 0:
            pos.entry_price = fill_price
        else:
            pos.entry_price = (pos.entry_price * pos.quantity + fill_price * signed_delta) / new_qty
        pos.quantity = new_qty
        return Decimal("0")

    direction = Decimal("1") if pos.quantity > 0 else Decimal("-1")
    reduce_qty = min(abs(signed_delta), abs(pos.quantity))
    realized = reduce_qty * direction * (fill_price - pos.entry_price) * multiplier
    pos.realized_pnl += realized

    if abs(signed_delta) > abs(pos.quantity):
        remaining = abs(signed_delta) - abs(pos.quantity)
        new_direction = Decimal("1") if signed_delta > 0 else Decimal("-1")
        pos.quantity = remaining * new_direction
        pos.entry_price = fill_price
    else:
        pos.quantity = pos.quantity + signed_delta
        if pos.quantity == 0:
            pos.entry_price = Decimal("0")
    return realized


def _settlement_boundaries_crossed(prev_ms: int | None, now_ms: int, interval_ms: int) -> list[int]:
    """Return every UTC-aligned funding-settlement boundary (a multiple of
    ``interval_ms`` since the epoch) that falls in ``(prev_ms, now_ms]``.

    When ``prev_ms`` is ``None`` (the first bar this symbol has been seen on), returns
    an empty list -- the caller establishes a baseline instead of retroactively
    settling every funding period that occurred before the backtest window started
    (there is no simulated position before the first bar to have accrued funding on).
    """
    if prev_ms is None:
        return []
    boundaries = []
    start = (prev_ms // interval_ms) * interval_ms
    boundary = start + interval_ms
    while boundary <= now_ms:
        boundaries.append(boundary)
        boundary += interval_ms
    return boundaries


@dataclass
class BacktestEngine:
    config: BacktestConfig

    def run(
        self,
        strategy: Strategy,
        *,
        contract_specs: dict[str, ContractSpec],
        events: Iterable[MultiSymbolEvent],
    ) -> BacktestResult:
        """Replay ``events`` (already strictly chronological -- see
        ``backtest.data_replay.merge_chronological``) through ``strategy``.

        ``contract_specs`` must be keyed by ``Symbol.canonical`` and contain an entry
        for every symbol that will appear in ``events`` -- a missing entry is a
        configuration error (raises ``KeyError``) rather than silently skipped, so a
        symbol is never quietly excluded from precision/notional/funding handling.
        """
        account = _Account(cash=self.config.initial_cash)
        positions: dict[str, _PositionState] = {}
        symbols: dict[str, Symbol] = {}
        last_price: dict[str, Decimal] = {}
        last_settlement_ms: dict[str, int] = {}
        equity_curve: list[tuple[Timestamp, Decimal]] = []
        fills: list[BacktestFill] = []
        closing_pnls: list[Decimal] = []
        warnings: list[str] = []

        risk_approver = BacktestRiskApprover(exchange=self.config.exchange, limits=self.config.risk_limits)

        for event in events:
            symbol = event.symbol
            candle = event.candle
            symbol_key = symbol.canonical
            symbols[symbol_key] = symbol

            spec = contract_specs.get(symbol_key)
            if spec is None:
                raise KeyError(f"no ContractSpec registered for symbol {symbol_key!r}")

            last_price[symbol_key] = candle.close

            if self.config.funding_enabled and spec.perpetual is not None:
                self._settle_funding(
                    symbol=symbol,
                    spec=spec,
                    candle=candle,
                    account=account,
                    positions=positions,
                    last_settlement_ms=last_settlement_ms,
                    fills=fills,
                )

            market = MarketSnapshot(symbol=symbol, latest_candle=candle, latest_tick=None, latest_orderbook=None)
            portfolio = self._portfolio_snapshot(positions, symbols, account, last_price)

            try:
                outputs = strategy.on_market_data(market, portfolio)
            except Exception as exc:  # noqa: BLE001 - a misbehaving strategy must not kill the whole backtest
                warnings.append(f"strategy raised {type(exc).__name__} at {candle.open_time.epoch_ms}: {exc}")
                outputs = []

            current_qty = positions[symbol_key].quantity if symbol_key in positions else Decimal("0")
            intents: list[OrderIntent] = []
            for item in outputs or []:
                if isinstance(item, TargetPosition):
                    intent = target_position_to_intent(
                        item, current_quantity=current_qty, min_delta_quantity=self.config.min_delta_quantity
                    )
                    if intent is not None:
                        intents.append(intent)
                elif isinstance(item, OrderIntent):
                    intents.append(item)
                else:
                    warnings.append(f"ignored unrecognized strategy output type {type(item).__name__}")

            for intent in intents:
                self._process_intent(
                    intent,
                    candle=candle,
                    spec=spec,
                    account=account,
                    positions=positions,
                    fills=fills,
                    closing_pnls=closing_pnls,
                    risk_approver=risk_approver,
                )
                current_qty = positions[symbol_key].quantity if symbol_key in positions else Decimal("0")

            equity = self._compute_equity(account, positions, last_price)
            realized_today = sum((p.realized_pnl for p in positions.values()), Decimal("0"))
            unrealized_today = self._compute_unrealized(positions, last_price)
            risk_approver.sync_daily_pnl(realized_pnl_today=realized_today, unrealized_pnl_today=unrealized_today)
            equity_curve.append((candle.close_time, equity))

        final_positions = {
            key: Position(
                symbol=symbols[key],
                side=PositionSide.LONG if pos.quantity > 0 else (PositionSide.SHORT if pos.quantity < 0 else PositionSide.FLAT),
                quantity=pos.quantity,
                entry_price=pos.entry_price,
                updated_at=Timestamp.now(),
                unrealized_pnl=(last_price.get(key, pos.entry_price) - pos.entry_price) * pos.quantity * pos.multiplier,
                realized_pnl=pos.realized_pnl,
            )
            for key, pos in positions.items()
        }

        metrics = compute_metrics(equity_curve, closing_pnls, bars_per_year=self.config.bars_per_year)
        return BacktestResult(
            equity_curve=equity_curve,
            fills=fills,
            final_cash=account.cash,
            final_positions=final_positions,
            metrics=metrics,
            warnings=warnings,
        )

    # ------------------------------------------------------------------
    # Internals
    # ------------------------------------------------------------------

    def _process_intent(
        self,
        intent: OrderIntent,
        *,
        candle: Candle,
        spec: ContractSpec,
        account: _Account,
        positions: dict[str, _PositionState],
        fills: list[BacktestFill],
        closing_pnls: list[Decimal],
        risk_approver: BacktestRiskApprover,
    ) -> None:
        symbol_key = intent.symbol.canonical
        pos = positions.setdefault(symbol_key, _PositionState())
        pos.multiplier = _contract_multiplier(spec)

        # --- trading-rule constraints: reuse core.precision.PrecisionRule, the single
        # rounding/validation authority this project already has, rather than a
        # second ad-hoc check. ---
        rounded_qty = spec.precision.quantity.round_down(intent.quantity)
        if rounded_qty <= 0:
            fills.append(
                BacktestFill(
                    timestamp=candle.close_time,
                    symbol_canonical=symbol_key,
                    side=intent.side,
                    quantity=intent.quantity,
                    price=candle.close,
                    fee=Decimal("0"),
                    realized_pnl=Decimal("0"),
                    is_maker=False,
                    rejected=True,
                    rejection_reason="quantity rounds to zero under the symbol's quantity precision step",
                )
            )
            return

        reference_price = candle.close
        if intent.order_type == OrderType.LIMIT and intent.price is not None:
            # Round conservatively: never pay more on a BUY / accept less on a SELL.
            if intent.side == OrderSide.BUY:
                limit_price = spec.precision.price.round_down(intent.price)
            else:
                limit_price = spec.precision.price.round_up(intent.price)
            # A resting limit order only fills this bar if the bar's range actually
            # touched its price -- the simplest, most common backtest convention for
            # OHLC-only data (no intrabar order of high/low is known, so this does not
            # try to guess whether high or low happened first).
            touched = candle.low <= limit_price <= candle.high
            if not touched:
                fills.append(
                    BacktestFill(
                        timestamp=candle.close_time,
                        symbol_canonical=symbol_key,
                        side=intent.side,
                        quantity=rounded_qty,
                        price=limit_price,
                        fee=Decimal("0"),
                        realized_pnl=Decimal("0"),
                        is_maker=True,
                        rejected=True,
                        rejection_reason="limit price not touched within this bar's high/low range",
                    )
                )
                return
            reference_price = limit_price
        elif spec.precision.price.step > 0:
            reference_price = spec.precision.price.round_half_up(reference_price)

        if not spec.precision.validate_notional(reference_price, rounded_qty):
            fills.append(
                BacktestFill(
                    timestamp=candle.close_time,
                    symbol_canonical=symbol_key,
                    side=intent.side,
                    quantity=rounded_qty,
                    price=reference_price,
                    fee=Decimal("0"),
                    realized_pnl=Decimal("0"),
                    is_maker=False,
                    rejected=True,
                    rejection_reason="order notional below the symbol's min_notional",
                )
            )
            return

        draft_order = Order(
            client_order_id=f"bt-{candle.open_time.epoch_ms}-{symbol_key}-{len(fills)}",
            symbol=intent.symbol,
            side=intent.side,
            order_type=intent.order_type,
            quantity=rounded_qty,
            price=intent.price,
            reduce_only=intent.reduce_only,
        )
        risk_result = risk_approver.approve(draft_order, reference_price=reference_price)
        if not risk_result.passed:
            fills.append(
                BacktestFill(
                    timestamp=candle.close_time,
                    symbol_canonical=symbol_key,
                    side=intent.side,
                    quantity=rounded_qty,
                    price=reference_price,
                    fee=Decimal("0"),
                    realized_pnl=Decimal("0"),
                    is_maker=False,
                    rejected=True,
                    rejection_reason=risk_result.reason,
                )
            )
            return

        signed_delta = rounded_qty if intent.side == OrderSide.BUY else -rounded_qty
        if intent.reduce_only:
            # A reduce-only intent must never grow the position or flip its sign: reject
            # it when flat or same-direction, otherwise clamp to the current magnitude.
            if pos.quantity == 0 or (signed_delta > 0) == (pos.quantity > 0):
                signed_delta = Decimal("0")
            elif abs(signed_delta) > abs(pos.quantity):
                signed_delta = abs(pos.quantity) if signed_delta > 0 else -abs(pos.quantity)
            if signed_delta == 0:
                fills.append(
                    BacktestFill(
                        timestamp=candle.close_time,
                        symbol_canonical=symbol_key,
                        side=intent.side,
                        quantity=rounded_qty,
                        price=reference_price,
                        fee=Decimal("0"),
                        realized_pnl=Decimal("0"),
                        is_maker=False,
                        rejected=True,
                        rejection_reason="reduce_only intent would open/increase a position (flat or same direction)",
                    )
                )
                return

        fill_cost = self.config.cost_model.fill(
            side=intent.side,
            order_type=intent.order_type,
            limit_price=reference_price if intent.order_type == OrderType.LIMIT and intent.price is not None else None,
            reference_price=reference_price,
            quantity=abs(signed_delta),
        )
        multiplier = pos.multiplier
        # cost_model.fill prices fees on fill_price * quantity; rescale to the true
        # contract notional (identical for spot, where multiplier == 1).
        fee = fill_cost.fee * multiplier
        realized = _apply_fill_to_position(pos, signed_delta, fill_cost.fill_price, multiplier)
        if realized != 0:
            closing_pnls.append(realized)

        account.cash -= signed_delta * fill_cost.fill_price * multiplier
        account.cash -= fee

        fills.append(
            BacktestFill(
                timestamp=candle.close_time,
                symbol_canonical=symbol_key,
                side=intent.side,
                quantity=abs(signed_delta),
                price=fill_cost.fill_price,
                fee=fee,
                realized_pnl=realized,
                is_maker=fill_cost.is_maker,
            )
        )

    def _settle_funding(
        self,
        *,
        symbol: Symbol,
        spec: ContractSpec,
        candle: Candle,
        account: _Account,
        positions: dict[str, _PositionState],
        last_settlement_ms: dict[str, int],
        fills: list[BacktestFill],
    ) -> None:
        symbol_key = symbol.canonical
        now_ms = candle.close_time.epoch_ms
        assert spec.perpetual is not None
        interval_ms = spec.perpetual.funding.interval_hours * 3_600_000

        prev_ms = last_settlement_ms.get(symbol_key)
        boundaries = _settlement_boundaries_crossed(prev_ms, now_ms, interval_ms)
        last_settlement_ms[symbol_key] = now_ms

        pos = positions.get(symbol_key)
        if pos is None or pos.quantity == 0 or not boundaries:
            return

        cap = spec.perpetual.funding.funding_rate_cap
        for boundary_ms in boundaries:
            rate = self.config.funding_simulator.rate_at_or_before(symbol_key, boundary_ms)
            if cap is not None:
                rate = max(-cap, min(cap, rate))
            payment = compute_funding_payment(
                position_quantity=pos.quantity,
                mark_price=candle.close,
                funding_rate=rate,
                contract_multiplier=spec.perpetual.contract_multiplier,
            )
            account.cash -= payment
            pos.realized_pnl -= payment
            fills.append(
                BacktestFill(
                    timestamp=Timestamp.from_ms(boundary_ms),
                    symbol_canonical=symbol_key,
                    side=None,
                    quantity=abs(pos.quantity),
                    price=candle.close,
                    fee=Decimal("0"),
                    realized_pnl=-payment,
                    is_maker=False,
                    is_funding=True,
                )
            )

    def _portfolio_snapshot(
        self,
        positions: dict[str, _PositionState],
        symbols: dict[str, Symbol],
        account: _Account,
        last_price: dict[str, Decimal],
    ) -> PortfolioSnapshot:
        position_list = []
        for key, pos in positions.items():
            if pos.quantity == 0:
                continue
            price = last_price.get(key, pos.entry_price)
            side = PositionSide.LONG if pos.quantity > 0 else PositionSide.SHORT
            unrealized = (price - pos.entry_price) * pos.quantity * pos.multiplier
            position_list.append(
                Position(
                    symbol=symbols[key],
                    side=side,
                    quantity=pos.quantity,
                    entry_price=pos.entry_price,
                    updated_at=Timestamp.now(),
                    unrealized_pnl=unrealized,
                    realized_pnl=pos.realized_pnl,
                )
            )
        balance = Balance(asset=self.config.quote_asset, free=account.cash, locked=Decimal("0"), updated_at=Timestamp.now())
        return PortfolioSnapshot(positions=tuple(position_list), balances=(balance,))

    @staticmethod
    def _compute_equity(
        account: _Account, positions: dict[str, _PositionState], last_price: dict[str, Decimal]
    ) -> Decimal:
        """Mark-to-market equity = cash + sum(quantity * latest price * contract multiplier).

        This is the same simplified spot-style notional accounting
        ``strategy.target_weight_strategy.TargetWeightStrategy`` and
        ``strategy.momentum_rotation_strategy.MomentumRotationStrategy`` already use
        for their own equity estimates (see those modules' docstrings) -- it does
        *not* model perpetual margin/leverage mechanics (initial/maintenance margin,
        cross vs isolated margin pooling). See ``backtest/README.md`` "Known
        limitations".
        """
        equity = account.cash
        for key, pos in positions.items():
            if pos.quantity == 0:
                continue
            price = last_price.get(key, pos.entry_price)
            equity += pos.quantity * price * pos.multiplier
        return equity

    @staticmethod
    def _compute_unrealized(positions: dict[str, _PositionState], last_price: dict[str, Decimal]) -> Decimal:
        total = Decimal("0")
        for key, pos in positions.items():
            if pos.quantity == 0:
                continue
            price = last_price.get(key, pos.entry_price)
            total += (price - pos.entry_price) * pos.quantity * pos.multiplier
        return total
