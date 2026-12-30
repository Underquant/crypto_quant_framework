"""Cost model for the backtest engine: trading fees, slippage, and perpetual funding.

Three independent, composable pieces, deliberately kept as small/transparent as
possible so a reviewer can audit exactly what each backtest run assumed:

* :class:`FeeSchedule` -- maker/taker fee rates, applied to fill notional.
* :class:`SlippageModel` -- how far the simulated fill price is pushed away from the
  bar's reference price. Two implementations are provided; see their docstrings for
  why each is a *simplification*, not a market-impact model.
* :class:`FundingSimulator` -- periodic funding settlement for linear-perpetual
  positions, aligned to UTC boundaries implied by
  ``core.contract.FundingSchedule.interval_hours`` (see ``compute_funding_payment``
  and ``backtest/README.md`` for the settlement-timing assumption).

Every rate/model here is a *parameter* the caller supplies (``backtest/engine.py``'s
``BacktestConfig``) -- this module has no built-in opinion about what a "realistic"
fee or slippage number is for any particular exchange/symbol.
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from decimal import Decimal

from core.market_data import OrderBookSnapshot
from core.order import OrderSide, OrderType


@dataclass(frozen=True, slots=True)
class FeeSchedule:
    """Linear fee rates applied to fill notional. Defaults are illustrative, not a
    recommendation for any specific exchange/tier -- always set these from the real
    account's actual fee tier before trusting a backtest's cost accounting."""

    maker_fee_rate: Decimal = Decimal("0.0002")
    taker_fee_rate: Decimal = Decimal("0.0005")

    def fee_rate(self, *, is_maker: bool) -> Decimal:
        return self.maker_fee_rate if is_maker else self.taker_fee_rate

    def compute_fee(self, notional: Decimal, *, is_maker: bool) -> Decimal:
        return abs(notional) * self.fee_rate(is_maker=is_maker)


class SlippageModel(ABC):
    """Maps (side, reference price, quantity[, orderbook]) to a simulated fill price."""

    @abstractmethod
    def adjusted_fill_price(
        self,
        *,
        side: OrderSide,
        reference_price: Decimal,
        quantity: Decimal,
        orderbook: OrderBookSnapshot | None = None,
    ) -> Decimal:
        raise NotImplementedError


@dataclass(frozen=True, slots=True)
class FixedBpsSlippageModel(SlippageModel):
    """Push the fill price away from the reference price by a fixed number of basis
    points, against the trader (buys fill higher, sells fill lower).

    Why this is the default, and why it is a simplification:
    Historical OHLCV candles (what ``storage/parquet_store.py`` actually stores and
    what this backtest engine replays) carry no order-book depth at all -- there is no
    real bid/ask spread or queue information to simulate against, only one close price
    per bar. A fixed-bps model is the simplest estimate that (a) is monotonic in trade
    direction, (b) requires no additional data the project doesn't already have, and
    (c) is easy to reason about and sanity-check by hand (see
    ``tests/test_backtest_cost_model.py``). It does NOT model market impact that scales
    with order size, queue position, or real spread dynamics -- a large order in this
    model costs the same per-unit slippage as a tiny one. Treat the chosen ``slippage_bps``
    as a deliberately crude, size-independent estimate of spread + minor impact, not a
    calibrated market-impact model.
    """

    slippage_bps: Decimal = Decimal("5")
    """Basis points (1 bps = 0.01%) applied against the trader's side."""

    def adjusted_fill_price(
        self,
        *,
        side: OrderSide,
        reference_price: Decimal,
        quantity: Decimal,
        orderbook: OrderBookSnapshot | None = None,
    ) -> Decimal:
        adjustment = reference_price * self.slippage_bps / Decimal("10000")
        if side == OrderSide.BUY:
            return reference_price + adjustment
        return reference_price - adjustment


@dataclass(frozen=True, slots=True)
class OrderBookDepthSlippageModel(SlippageModel):
    """Walk a supplied :class:`~core.market_data.OrderBookSnapshot`'s levels to estimate
    a size-aware average fill price, falling back to ``fallback`` when no order book is
    available for this bar (which, for a candle-only backtest, is every bar unless the
    caller separately supplies order-book snapshots).

    Why this is still a *simplified estimate*, not a real order-book simulation:
    * It consumes a single, static snapshot -- it does not model the book refilling or
      reacting to the simulated order (no market impact propagates to later bars, no
      other participants react).
    * It assumes the whole simulated quantity can be filled by \"eating\" through the
      snapshot's visible levels instantly, with no latency and no partial fill spread
      across time -- a real market order can experience both.
    * If the visible levels are insufficient to fill the whole quantity, the remainder
      is conservatively priced at the worst (last) visible level rather than estimating
      further depth, which is a crude worst-case assumption, not a modeled one.
    * Historical order-book snapshots are far more expensive to store/replay than
      candles and this project's ``storage/`` layer has no order-book history pipeline
      wired up yet -- in practice, every call this engine makes to this model will hit
      the ``fallback`` path (``orderbook=None``) unless a caller separately threads
      order-book snapshots through. It is provided so the interface exists and is
      exercised by a direct unit test, not because this backtest engine currently has a
      historical order-book data source to feed it from.
    """

    fallback: SlippageModel = field(default_factory=FixedBpsSlippageModel)

    def adjusted_fill_price(
        self,
        *,
        side: OrderSide,
        reference_price: Decimal,
        quantity: Decimal,
        orderbook: OrderBookSnapshot | None = None,
    ) -> Decimal:
        if orderbook is None:
            return self.fallback.adjusted_fill_price(
                side=side, reference_price=reference_price, quantity=quantity
            )
        levels = orderbook.asks if side == OrderSide.BUY else orderbook.bids
        if not levels:
            return self.fallback.adjusted_fill_price(
                side=side, reference_price=reference_price, quantity=quantity
            )

        remaining = quantity
        notional = Decimal("0")
        filled = Decimal("0")
        last_price = levels[0].price
        for level in levels:
            if remaining <= 0:
                break
            take = min(remaining, level.quantity)
            if take <= 0:
                continue
            notional += take * level.price
            filled += take
            remaining -= take
            last_price = level.price

        if filled <= 0:
            return self.fallback.adjusted_fill_price(
                side=side, reference_price=reference_price, quantity=quantity
            )
        if remaining > 0:
            # Book not deep enough to fill the whole order: price the unfilled
            # remainder at the worst visible level as a conservative placeholder
            # rather than guessing at unseen deeper liquidity.
            notional += remaining * last_price
            filled += remaining
        return notional / filled


@dataclass(frozen=True, slots=True)
class FillCost:
    """The economics of one simulated fill."""

    fill_price: Decimal
    fee: Decimal
    notional: Decimal
    is_maker: bool


@dataclass
class CostModel:
    """Bundles the fee schedule and slippage model into one "price this fill" call.

    A LIMIT order whose price already satisfied the bar's touch condition (checked by
    the caller, ``backtest/engine.py``, before invoking this) is treated as a maker
    fill at its own limit price with no slippage applied -- it is a resting order that
    was already sitting at a specific price, not a market order sweeping through the
    book. A MARKET order (or a LIMIT order with no price) is treated as a taker fill at
    the configured ``slippage_model``'s adjusted price. This maker/taker split is a
    simplification (see ``backtest/README.md``): it does not model a limit order
    resting for multiple bars, partial fills of a limit order, or maker rebates/taker
    fee tiers beyond the two flat rates configured.
    """

    fee_schedule: FeeSchedule = field(default_factory=FeeSchedule)
    slippage_model: SlippageModel = field(default_factory=FixedBpsSlippageModel)

    def fill(
        self,
        *,
        side: OrderSide,
        order_type: OrderType,
        limit_price: Decimal | None,
        reference_price: Decimal,
        quantity: Decimal,
        orderbook: OrderBookSnapshot | None = None,
    ) -> FillCost:
        is_maker = order_type == OrderType.LIMIT and limit_price is not None
        if is_maker:
            fill_price = limit_price
        else:
            fill_price = self.slippage_model.adjusted_fill_price(
                side=side, reference_price=reference_price, quantity=quantity, orderbook=orderbook
            )
        notional = fill_price * quantity
        fee = self.fee_schedule.compute_fee(notional, is_maker=is_maker)
        return FillCost(fill_price=fill_price, fee=fee, notional=notional, is_maker=is_maker)


def compute_funding_payment(
    *,
    position_quantity: Decimal,
    mark_price: Decimal,
    funding_rate: Decimal,
    contract_multiplier: Decimal = Decimal("1"),
) -> Decimal:
    """Funding payment for one settlement, in quote currency.

    Convention (matches the common perpetual-swap convention used across Binance/Bybit/
    Hyperliquid-style venues, see ``core/contract.py``'s ``FundingSchedule``): a
    *positive* result means the position holder PAYS this amount (cash decreases); a
    *negative* result means the position holder RECEIVES it. A long position
    (``position_quantity`` > 0) pays when ``funding_rate`` > 0; a short position pays
    when ``funding_rate`` < 0 -- i.e. ``payment = position_quantity * mark_price *
    contract_multiplier * funding_rate`` with no sign flip needed, because a short's
    ``position_quantity`` is already negative.
    """
    return position_quantity * mark_price * contract_multiplier * funding_rate


@dataclass
class FundingSimulator:
    """Supplies the funding rate to apply at a given settlement time for a symbol.

    ``funding_rate_history`` should hold real, historically-settled
    :class:`~core.market_data.FundingEvent` rows for a symbol (e.g. loaded from
    ``storage/`` the same way candles are, via ``storage.duckdb_query``) sorted
    ascending by timestamp, when available -- :meth:`rate_at_or_before` only ever
    considers events at or before the settlement instant being evaluated, so this
    cannot leak a future funding rate into a past settlement.

    When no real funding-rate history is supplied for a symbol (the common case: this
    project's ``storage/`` layer has no funding-rate backfill pipeline wired up yet),
    :attr:`assumed_funding_rate` is used instead for every settlement of that symbol.
    This is a flat, constant placeholder -- real funding rates vary continuously with
    market conditions -- and must be treated as a deliberately crude assumption, not a
    historically accurate reconstruction. See ``backtest/README.md`` "Known
    limitations".
    """

    funding_rate_history: dict[str, list] = field(default_factory=dict)
    """symbol.canonical -> ascending-by-timestamp list of core.market_data.FundingEvent."""

    assumed_funding_rate: Decimal = Decimal("0")

    def rate_at_or_before(self, symbol_canonical: str, at_ms: int) -> Decimal:
        events = self.funding_rate_history.get(symbol_canonical, [])
        candidate = None
        for event in events:
            if event.timestamp.epoch_ms <= at_ms:
                candidate = event
            else:
                break
        return candidate.funding_rate if candidate is not None else self.assumed_funding_rate
