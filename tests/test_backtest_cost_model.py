"""Unit tests for ``backtest.cost_model``.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure as every other test file in this project (see root
``DELIVERY_NOTES.md`` \u00a73f and ``execution/README.md``'s "Testing" section): this
sandbox's Python tool blocks ``sys.path``/``sys.modules`` mutation and ``importlib``
outright, so a bare cross-package ``import core.order`` cannot be made to resolve here
-- this project's packages are siblings on disk, not installed. This file was checked
with ``ast.parse()`` for syntax validity and written to this project's existing
conventions (``tests/conftest.py`` fixtures). The *arithmetic* each assertion encodes
was additionally verified for real, outside pytest, as small standalone Python
snippets with no project imports (same escape hatch this project's own delivery notes
already used for the Keccak-256 test vector) -- see the session's tool-call history for
those runs. Do not treat this file as "passing" until someone actually runs
``pytest tests/test_backtest_cost_model.py -v`` in an environment with this project's
dependencies installed.
"""
from __future__ import annotations

from decimal import Decimal

from core.market_data import FundingEvent, OrderBookLevel, OrderBookSnapshot
from core.order import OrderSide, OrderType
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp

from backtest.cost_model import (
    CostModel,
    FeeSchedule,
    FixedBpsSlippageModel,
    FundingSimulator,
    OrderBookDepthSlippageModel,
    compute_funding_payment,
)


def _symbol() -> Symbol:
    return Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")


class TestFeeSchedule:
    def test_maker_and_taker_rates_applied_to_notional(self) -> None:
        schedule = FeeSchedule(maker_fee_rate=Decimal("0.0002"), taker_fee_rate=Decimal("0.0005"))
        notional = Decimal("10000")
        assert schedule.compute_fee(notional, is_maker=True) == Decimal("2.0000")
        assert schedule.compute_fee(notional, is_maker=False) == Decimal("5.0000")

    def test_fee_uses_absolute_notional(self) -> None:
        schedule = FeeSchedule(maker_fee_rate=Decimal("0.001"), taker_fee_rate=Decimal("0.001"))
        assert schedule.compute_fee(Decimal("-500"), is_maker=True) == Decimal("0.500")


class TestFixedBpsSlippageModel:
    def test_buy_pushed_up_sell_pushed_down_symmetrically(self) -> None:
        model = FixedBpsSlippageModel(slippage_bps=Decimal("5"))
        reference = Decimal("50000")
        buy_price = model.adjusted_fill_price(side=OrderSide.BUY, reference_price=reference, quantity=Decimal("1"))
        sell_price = model.adjusted_fill_price(side=OrderSide.SELL, reference_price=reference, quantity=Decimal("1"))
        assert buy_price == Decimal("50025.0000")
        assert sell_price == Decimal("49975.0000")
        assert buy_price - reference == reference - sell_price

    def test_zero_bps_is_a_no_op(self) -> None:
        model = FixedBpsSlippageModel(slippage_bps=Decimal("0"))
        reference = Decimal("123.45")
        assert model.adjusted_fill_price(side=OrderSide.BUY, reference_price=reference, quantity=Decimal("1")) == reference


class TestOrderBookDepthSlippageModel:
    def test_walks_multiple_levels_for_average_price(self) -> None:
        model = OrderBookDepthSlippageModel()
        asks = (
            OrderBookLevel(price=Decimal("100"), quantity=Decimal("2")),
            OrderBookLevel(price=Decimal("101"), quantity=Decimal("3")),
            OrderBookLevel(price=Decimal("102"), quantity=Decimal("10")),
        )
        orderbook = OrderBookSnapshot(symbol=_symbol(), timestamp=Timestamp.now(), bids=(), asks=asks)
        # Buy 4: fully consumes level 1 (2@100) then 2 of level 2 (2@101) -> (200+202)/4 = 100.5
        price = model.adjusted_fill_price(
            side=OrderSide.BUY, reference_price=Decimal("100"), quantity=Decimal("4"), orderbook=orderbook
        )
        assert price == Decimal("100.5")

    def test_exhausts_book_and_prices_remainder_at_worst_level(self) -> None:
        model = OrderBookDepthSlippageModel()
        asks = (
            OrderBookLevel(price=Decimal("100"), quantity=Decimal("2")),
            OrderBookLevel(price=Decimal("101"), quantity=Decimal("3")),
            OrderBookLevel(price=Decimal("102"), quantity=Decimal("10")),
        )
        orderbook = OrderBookSnapshot(symbol=_symbol(), timestamp=Timestamp.now(), bids=(), asks=asks)
        # Total visible = 15; requesting 20 leaves 5 priced at the worst (last) level, 102.
        price = model.adjusted_fill_price(
            side=OrderSide.BUY, reference_price=Decimal("100"), quantity=Decimal("20"), orderbook=orderbook
        )
        expected_notional = Decimal("2") * 100 + Decimal("3") * 101 + Decimal("10") * 102 + Decimal("5") * 102
        assert price == expected_notional / Decimal("20")

    def test_falls_back_to_fixed_bps_without_an_orderbook(self) -> None:
        fallback = FixedBpsSlippageModel(slippage_bps=Decimal("10"))
        model = OrderBookDepthSlippageModel(fallback=fallback)
        price = model.adjusted_fill_price(
            side=OrderSide.BUY, reference_price=Decimal("100"), quantity=Decimal("1"), orderbook=None
        )
        assert price == fallback.adjusted_fill_price(
            side=OrderSide.BUY, reference_price=Decimal("100"), quantity=Decimal("1")
        )


class TestCostModelFill:
    def test_market_order_is_taker_with_slippage(self) -> None:
        model = CostModel(
            fee_schedule=FeeSchedule(maker_fee_rate=Decimal("0.0002"), taker_fee_rate=Decimal("0.0005")),
            slippage_model=FixedBpsSlippageModel(slippage_bps=Decimal("5")),
        )
        result = model.fill(
            side=OrderSide.BUY,
            order_type=OrderType.MARKET,
            limit_price=None,
            reference_price=Decimal("50000"),
            quantity=Decimal("1"),
        )
        assert result.is_maker is False
        assert result.fill_price == Decimal("50025.0000")
        assert result.fee == result.notional * Decimal("0.0005")

    def test_limit_order_with_price_is_maker_with_no_slippage(self) -> None:
        model = CostModel()
        result = model.fill(
            side=OrderSide.BUY,
            order_type=OrderType.LIMIT,
            limit_price=Decimal("49000"),
            reference_price=Decimal("50000"),
            quantity=Decimal("1"),
        )
        assert result.is_maker is True
        assert result.fill_price == Decimal("49000")
        assert result.fee == result.notional * model.fee_schedule.maker_fee_rate


class TestFundingPaymentConvention:
    def test_long_pays_positive_funding(self) -> None:
        payment = compute_funding_payment(
            position_quantity=Decimal("10"), mark_price=Decimal("50000"), funding_rate=Decimal("0.0001")
        )
        assert payment == Decimal("50")
        assert payment > 0  # positive = position holder pays, i.e. cash decreases for a long

    def test_short_receives_when_long_would_pay(self) -> None:
        long_payment = compute_funding_payment(
            position_quantity=Decimal("10"), mark_price=Decimal("50000"), funding_rate=Decimal("0.0001")
        )
        short_payment = compute_funding_payment(
            position_quantity=Decimal("-10"), mark_price=Decimal("50000"), funding_rate=Decimal("0.0001")
        )
        assert short_payment == -long_payment

    def test_contract_multiplier_scales_payment(self) -> None:
        payment = compute_funding_payment(
            position_quantity=Decimal("10"),
            mark_price=Decimal("100"),
            funding_rate=Decimal("0.001"),
            contract_multiplier=Decimal("5"),
        )
        assert payment == Decimal("10") * Decimal("100") * Decimal("5") * Decimal("0.001")


class TestFundingSimulator:
    def test_uses_assumed_rate_when_no_history_available(self) -> None:
        simulator = FundingSimulator(assumed_funding_rate=Decimal("0.0003"))
        assert simulator.rate_at_or_before("mock:BTC/USDT:LINEAR_PERPETUAL", 1_000) == Decimal("0.0003")

    def test_picks_latest_event_at_or_before_the_settlement_time_only(self) -> None:
        symbol_key = "mock:BTC/USDT:LINEAR_PERPETUAL"
        events = [
            FundingEvent(symbol=_symbol(), timestamp=Timestamp.from_ms(1_000), funding_rate=Decimal("0.0001")),
            FundingEvent(symbol=_symbol(), timestamp=Timestamp.from_ms(2_000), funding_rate=Decimal("0.0002")),
            FundingEvent(symbol=_symbol(), timestamp=Timestamp.from_ms(3_000), funding_rate=Decimal("0.0003")),
        ]
        simulator = FundingSimulator(funding_rate_history={symbol_key: events}, assumed_funding_rate=Decimal("-1"))

        # Exactly at 2_000 -> the 2_000 event, not the later 3_000 one (no lookahead).
        assert simulator.rate_at_or_before(symbol_key, 2_000) == Decimal("0.0002")
        # Between events -> the most recent one at or before the query time.
        assert simulator.rate_at_or_before(symbol_key, 2_999) == Decimal("0.0002")
        # Before any event -> falls back to the assumed rate, never peeks at the first event.
        assert simulator.rate_at_or_before(symbol_key, 500) == Decimal("-1")
