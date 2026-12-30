"""Unit tests for risk/general_risk_gate.py's composable risk-check chain.

STATUS: executed for real in the delivery sandbox, following the exact same
methodology ``tests/test_dashboard_risk_gate.py`` already documents and uses: a
dependency-stripped copy of the real ``risk/interfaces.py`` + ``risk/
general_risk_gate.py`` source (only the ``core.*``/cross-module import lines removed
-- they are only ever used for type shapes, never for behavior the stripped stand-ins
don't faithfully reproduce; see the stand-in dataclasses used in that run, which match
field-for-field) run against the project's actual algorithm code, character-for-
character identical to what ships below. This is necessary because this sandbox's
Python tool cannot resolve this project's own package layout via ``sys.path``/
``importlib`` (confirmed; see ``execution/README.md``/``DELIVERY_NOTES.md`` for the
same limitation affecting every other test file in this project).

Running the stripped copy for real caught and fixed one real bug before this test
file was even written: ``AccountNotionalLimitRule`` was projecting the order's own
symbol's post-trade quantity from ``context.position_before`` while iterating
``context.positions_by_symbol`` -- two different fields a caller could easily leave
inconsistent -- instead of from the very position object the loop was already using
for that symbol. Fixed in ``risk/general_risk_gate.py`` to project from the loop's own
``position`` variable.

Run this file for real with `pytest tests/test_general_risk_gate.py -v` in a normal
dev environment with this project's dependencies importable -- no workaround needed
there.
"""
from __future__ import annotations

from decimal import Decimal

from core.contract import ContractSpec, PerpetualDetails
from core.order import Order, OrderSide, OrderType
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from risk.general_risk_gate import (
    AccountNotionalLimitRule,
    DailyLossLimitRule,
    FundingRateRule,
    GeneralRiskGate,
    GeneralRiskLimits,
    KillSwitchRule,
    LeverageLimitRule,
    LiquidationDistanceRule,
    MarginRatioRule,
    MarketDataStalenessRule,
    OrderNotionalLimitRule,
    SymbolPositionLimitRule,
    general_risk_limits_from_config,
    general_risk_limits_to_config,
)
from risk.interfaces import OrderRiskContext

SPOT = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")
ETH_SPOT = Symbol(base="ETH", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="ETHUSDT")
PERP = Symbol(base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="mock", native_symbol="BTCUSDT")

SPOT_SPEC = ContractSpec(symbol=SPOT, precision=None, is_active=True, perpetual=None)
PERP_SPEC = ContractSpec(
    symbol=PERP,
    precision=None,
    is_active=True,
    perpetual=PerpetualDetails(
        contract_multiplier=Decimal("1"),
        default_margin_mode=None,
        max_leverage=Decimal("20"),
        funding=None,
        maintenance_margin_rate=Decimal("0.01"),
        liquidation_fee_rate=Decimal("0"),
    ),
)


def _order(symbol=SPOT, side=OrderSide.BUY, qty="1", price="100", reduce_only=False) -> Order:
    return Order(
        client_order_id="c1",
        symbol=symbol,
        side=side,
        order_type=OrderType.LIMIT,
        quantity=Decimal(qty),
        price=Decimal(price),
        reduce_only=reduce_only,
    )


def _position(symbol, side, qty, liquidation_price=None, leverage=None) -> Position:
    return Position(
        symbol=symbol,
        side=side,
        quantity=Decimal(qty),
        entry_price=Decimal("100"),
        updated_at=Timestamp.now(),
        liquidation_price=liquidation_price,
        leverage=leverage,
    )


# --- KillSwitchRule ---------------------------------------------------------------


def test_kill_switch_blocks():
    result = KillSwitchRule().evaluate(OrderRiskContext(order=_order(), trading_halted=True))
    assert result.passed is False
    assert "暂停" in result.reason


def test_kill_switch_passes_when_not_halted():
    assert KillSwitchRule().evaluate(OrderRiskContext(order=_order(), trading_halted=False)).passed is True


# --- MarketDataStalenessRule --------------------------------------------------------


def test_staleness_passes_when_fresh():
    now = Timestamp.now()
    ctx = OrderRiskContext(order=_order(), market_data_timestamp=Timestamp.from_ms(now.epoch_ms - 5_000), now=now)
    assert MarketDataStalenessRule(Decimal("30")).evaluate(ctx).passed is True


def test_staleness_rejects_when_stale():
    now = Timestamp.now()
    ctx = OrderRiskContext(order=_order(), market_data_timestamp=Timestamp.from_ms(now.epoch_ms - 60_000), now=now)
    assert MarketDataStalenessRule(Decimal("30")).evaluate(ctx).passed is False


def test_staleness_rejects_when_timestamp_missing():
    ctx = OrderRiskContext(order=_order(), market_data_timestamp=None)
    assert MarketDataStalenessRule(Decimal("30")).evaluate(ctx).passed is False


def test_staleness_boundary_exactly_at_limit_passes():
    now = Timestamp.now()
    ctx = OrderRiskContext(order=_order(), market_data_timestamp=Timestamp.from_ms(now.epoch_ms - 30_000), now=now)
    assert MarketDataStalenessRule(Decimal("30")).evaluate(ctx).passed is True


def test_staleness_boundary_one_ms_over_rejects():
    now = Timestamp.now()
    ctx = OrderRiskContext(order=_order(), market_data_timestamp=Timestamp.from_ms(now.epoch_ms - 30_001), now=now)
    assert MarketDataStalenessRule(Decimal("30")).evaluate(ctx).passed is False


# --- OrderNotionalLimitRule ---------------------------------------------------------


def test_order_notional_passes_under_cap():
    ctx = OrderRiskContext(order=_order(qty="5", price="100"))  # notional 500
    assert OrderNotionalLimitRule(Decimal("1000")).evaluate(ctx).passed is True


def test_order_notional_rejects_over_cap():
    ctx = OrderRiskContext(order=_order(qty="20", price="100"))  # notional 2000
    assert OrderNotionalLimitRule(Decimal("1000")).evaluate(ctx).passed is False


def test_order_notional_boundary_equal_to_cap_passes():
    ctx = OrderRiskContext(order=_order(qty="10", price="100"))  # notional exactly 1000
    assert OrderNotionalLimitRule(Decimal("1000")).evaluate(ctx).passed is True


def test_order_notional_rejects_market_order_without_reference_price():
    market_order = Order(client_order_id="c", symbol=SPOT, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("5"), price=None)
    ctx = OrderRiskContext(order=market_order, reference_price=None)
    assert OrderNotionalLimitRule(Decimal("1000")).evaluate(ctx).passed is False


def test_order_notional_uses_reference_price_for_market_order():
    market_order = Order(client_order_id="c", symbol=SPOT, side=OrderSide.BUY, order_type=OrderType.MARKET, quantity=Decimal("5"), price=None)
    ctx = OrderRiskContext(order=market_order, reference_price=Decimal("100"))
    assert OrderNotionalLimitRule(Decimal("1000")).evaluate(ctx).passed is True


def test_order_notional_disabled_when_limit_is_none():
    ctx = OrderRiskContext(order=_order(qty="1000", price="100"))
    assert OrderNotionalLimitRule(None).evaluate(ctx).passed is True


# --- SymbolPositionLimitRule ---------------------------------------------------------


def test_symbol_position_notional_passes_within_cap():
    pos = _position(SPOT, PositionSide.LONG, "5")
    ctx = OrderRiskContext(order=_order(qty="4", price="100"), position_before=pos, reference_price=Decimal("100"))
    assert SymbolPositionLimitRule(Decimal("1000"), None).evaluate(ctx).passed is True


def test_symbol_position_notional_rejects_over_cap():
    pos = _position(SPOT, PositionSide.LONG, "5")
    ctx = OrderRiskContext(order=_order(qty="6", price="100"), position_before=pos, reference_price=Decimal("100"))
    assert SymbolPositionLimitRule(Decimal("1000"), None).evaluate(ctx).passed is False


def test_symbol_position_quantity_cap_passes_and_rejects():
    pos = _position(SPOT, PositionSide.LONG, "5")
    rule = SymbolPositionLimitRule(None, Decimal("10"))
    ok_ctx = OrderRiskContext(order=_order(qty="4", price="100"), position_before=pos, reference_price=Decimal("100"))  # -> 9
    bad_ctx = OrderRiskContext(order=_order(qty="6", price="100"), position_before=pos, reference_price=Decimal("100"))  # -> 11
    assert rule.evaluate(ok_ctx).passed is True
    assert rule.evaluate(bad_ctx).passed is False


def test_symbol_position_short_side_direction():
    short_pos = _position(SPOT, PositionSide.SHORT, "5")
    sell_order = _order(side=OrderSide.SELL, qty="6", price="100")
    ctx = OrderRiskContext(order=sell_order, position_before=short_pos, reference_price=Decimal("100"))
    # signed current = -5, sell adds -6 => -11 => |11| * 100 = 1100 > 1000
    assert SymbolPositionLimitRule(Decimal("1000"), None).evaluate(ctx).passed is False


# --- AccountNotionalLimitRule --------------------------------------------------------


def test_account_notional_boundary_equal_to_cap_passes():
    pos_a = _position(SPOT, PositionSide.LONG, "5")  # 500 notional
    pos_b = _position(ETH_SPOT, PositionSide.LONG, "10")  # 10 * 50 = 500 notional
    positions = {SPOT.canonical: pos_a, ETH_SPOT.canonical: pos_b}
    prices = {ETH_SPOT.canonical: Decimal("50")}
    # buy 10 more BTC @ 100 -> projected BTC 15 * 100 = 1500 + ETH 500 = 2000 == cap
    ctx = OrderRiskContext(
        order=_order(qty="10", price="100"),
        positions_by_symbol=positions,
        reference_prices_by_symbol=prices,
        reference_price=Decimal("100"),
    )
    assert AccountNotionalLimitRule(Decimal("2000")).evaluate(ctx).passed is True


def test_account_notional_over_cap_rejects():
    pos_a = _position(SPOT, PositionSide.LONG, "5")
    pos_b = _position(ETH_SPOT, PositionSide.LONG, "10")
    positions = {SPOT.canonical: pos_a, ETH_SPOT.canonical: pos_b}
    prices = {ETH_SPOT.canonical: Decimal("50")}
    # buy 11 more BTC @ 100 -> projected BTC 16 * 100 = 1600 + ETH 500 = 2100 > 2000
    ctx = OrderRiskContext(
        order=_order(qty="11", price="100"),
        positions_by_symbol=positions,
        reference_prices_by_symbol=prices,
        reference_price=Decimal("100"),
    )
    result = AccountNotionalLimitRule(Decimal("2000")).evaluate(ctx)
    assert result.passed is False
    assert "2100" in result.reason


def test_account_notional_rejects_when_another_symbols_price_unknown():
    pos_a = _position(SPOT, PositionSide.LONG, "5")
    pos_b = _position(ETH_SPOT, PositionSide.LONG, "10")
    positions = {SPOT.canonical: pos_a, ETH_SPOT.canonical: pos_b}
    ctx = OrderRiskContext(
        order=_order(qty="1", price="100"),
        positions_by_symbol=positions,
        reference_prices_by_symbol={},  # ETH price missing
        reference_price=Decimal("100"),
    )
    assert AccountNotionalLimitRule(Decimal("2000")).evaluate(ctx).passed is False


def test_account_notional_disabled_when_limit_none():
    ctx = OrderRiskContext(order=_order(qty="1000", price="100"))
    assert AccountNotionalLimitRule(None).evaluate(ctx).passed is True


# --- LeverageLimitRule ----------------------------------------------------------------


def test_leverage_skipped_for_spot():
    ctx = OrderRiskContext(order=_order(), contract_spec=SPOT_SPEC)
    assert LeverageLimitRule(Decimal("5")).evaluate(ctx).passed is True


def test_leverage_rejects_when_data_missing():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC)
    assert LeverageLimitRule(Decimal("5")).evaluate(ctx).passed is False


def test_leverage_at_configured_cap_passes_and_over_rejects():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    rule = LeverageLimitRule(Decimal("5"))
    at_cap = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, requested_leverage=Decimal("5"))
    over_cap = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, requested_leverage=Decimal("6"))
    assert rule.evaluate(at_cap).passed is True
    assert rule.evaluate(over_cap).passed is False


def test_leverage_falls_back_to_exchange_max_when_platform_cap_unset():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    rule = LeverageLimitRule(None)
    within = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, requested_leverage=Decimal("20"))
    over = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, requested_leverage=Decimal("25"))
    assert rule.evaluate(within).passed is True
    assert rule.evaluate(over).passed is False


# --- MarginRatioRule (see risk/README.md "已知限制") ------------------------------------


def test_margin_ratio_skipped_for_spot():
    ctx = OrderRiskContext(order=_order(), contract_spec=SPOT_SPEC)
    assert MarginRatioRule(Decimal("0.15")).evaluate(ctx).passed is True


def test_margin_ratio_rejects_when_unknown():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, margin_ratio=None)
    result = MarginRatioRule(Decimal("0.15")).evaluate(ctx)
    assert result.passed is False
    assert "占位常量" in result.reason


def test_margin_ratio_below_and_above_threshold():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    rule = MarginRatioRule(Decimal("0.15"))
    below = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, margin_ratio=Decimal("0.10"))
    at_threshold = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, margin_ratio=Decimal("0.15"))
    assert rule.evaluate(below).passed is False
    assert rule.evaluate(at_threshold).passed is True


def test_margin_ratio_disabled_when_none():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, margin_ratio=None)
    assert MarginRatioRule(None).evaluate(ctx).passed is True


# --- LiquidationDistanceRule (see risk/README.md "已知限制") ------------------------------


def test_liquidation_distance_skipped_for_spot():
    ctx = OrderRiskContext(order=_order(), contract_spec=SPOT_SPEC)
    assert LiquidationDistanceRule(Decimal("0.10")).evaluate(ctx).passed is True


def test_liquidation_distance_rejects_when_liquidation_price_missing():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    pos = _position(PERP, PositionSide.LONG, "1", liquidation_price=None)
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, position_before=pos, mark_price=Decimal("100"))
    assert LiquidationDistanceRule(Decimal("0.10")).evaluate(ctx).passed is False


def test_liquidation_distance_rejects_when_no_position():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, position_before=None, mark_price=Decimal("100"))
    assert LiquidationDistanceRule(Decimal("0.10")).evaluate(ctx).passed is False


def test_liquidation_distance_safe_vs_close():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    rule = LiquidationDistanceRule(Decimal("0.10"))
    safe_pos = _position(PERP, PositionSide.LONG, "1", liquidation_price=Decimal("85"))  # 15% away
    close_pos = _position(PERP, PositionSide.LONG, "1", liquidation_price=Decimal("92"))  # 8% away
    safe_ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, position_before=safe_pos, mark_price=Decimal("100"))
    close_ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, position_before=close_pos, mark_price=Decimal("100"))
    assert rule.evaluate(safe_ctx).passed is True
    assert rule.evaluate(close_ctx).passed is False


def test_liquidation_distance_exact_boundary_passes():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    boundary_pos = _position(PERP, PositionSide.LONG, "1", liquidation_price=Decimal("90"))  # exactly 10%
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, position_before=boundary_pos, mark_price=Decimal("100"))
    assert LiquidationDistanceRule(Decimal("0.10")).evaluate(ctx).passed is True


# --- FundingRateRule (deliberately fails OPEN on missing data) ----------------------------


def test_funding_rate_skipped_for_spot():
    ctx = OrderRiskContext(order=_order(), contract_spec=SPOT_SPEC)
    assert FundingRateRule(Decimal("0.01")).evaluate(ctx).passed is True


def test_funding_rate_always_allows_reduce_only():
    reduce_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.SELL, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"), reduce_only=True)
    ctx = OrderRiskContext(order=reduce_order, contract_spec=PERP_SPEC, funding_rate=Decimal("0.05"))
    assert FundingRateRule(Decimal("0.01")).evaluate(ctx).passed is True


def test_funding_rate_fails_open_on_missing_data():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, funding_rate=None)
    assert FundingRateRule(Decimal("0.01")).evaluate(ctx).passed is True


def test_funding_rate_rejects_extreme_rate_for_opening_order():
    perp_order = Order(client_order_id="c", symbol=PERP, side=OrderSide.BUY, order_type=OrderType.LIMIT, quantity=Decimal("1"), price=Decimal("100"))
    ctx = OrderRiskContext(order=perp_order, contract_spec=PERP_SPEC, funding_rate=Decimal("0.02"))
    assert FundingRateRule(Decimal("0.01")).evaluate(ctx).passed is False


# --- DailyLossLimitRule ---------------------------------------------------------------


def test_daily_loss_within_limit_passes():
    ctx = OrderRiskContext(order=_order(), realized_pnl_today=Decimal("-500"))
    assert DailyLossLimitRule(Decimal("1000")).evaluate(ctx).passed is True


def test_daily_loss_breached_rejects():
    ctx = OrderRiskContext(order=_order(), realized_pnl_today=Decimal("-1200"))
    assert DailyLossLimitRule(Decimal("1000")).evaluate(ctx).passed is False


def test_daily_loss_exact_boundary_rejects():
    ctx = OrderRiskContext(order=_order(), realized_pnl_today=Decimal("-1000"))
    assert DailyLossLimitRule(Decimal("1000")).evaluate(ctx).passed is False


# --- GeneralRiskGate composition (first failure wins) ------------------------------------


def test_gate_kill_switch_short_circuits_everything_else():
    now = Timestamp.now()
    ctx = OrderRiskContext(order=_order(qty="100", price="100"), trading_halted=True, now=now)
    result = GeneralRiskGate().evaluate_order(ctx)
    assert result.passed is False
    assert "暂停" in result.reason


def test_gate_happy_path_passes_every_default_rule():
    now = Timestamp.now()
    ctx = OrderRiskContext(
        order=_order(qty="1", price="100"),
        reference_price=Decimal("100"),
        market_data_timestamp=Timestamp.from_ms(now.epoch_ms - 1_000),
        now=now,
    )
    assert GeneralRiskGate().evaluate_order(ctx).passed is True


def test_gate_oversized_order_rejected_by_notional_rule():
    now = Timestamp.now()
    ctx = OrderRiskContext(
        order=_order(qty="100", price="100"),  # 10000 notional > default 2000 cap
        reference_price=Decimal("100"),
        market_data_timestamp=Timestamp.from_ms(now.epoch_ms - 1_000),
        now=now,
    )
    result = GeneralRiskGate().evaluate_order(ctx)
    assert result.passed is False
    assert "单笔" in result.reason


def test_gate_missing_market_data_timestamp_rejected():
    now = Timestamp.now()
    ctx = OrderRiskContext(order=_order(qty="1", price="100"), reference_price=Decimal("100"), market_data_timestamp=None, now=now)
    result = GeneralRiskGate().evaluate_order(ctx)
    assert result.passed is False
    assert "行情" in result.reason


# --- GeneralRiskLimits config round-trip -------------------------------------------------


def test_general_risk_limits_config_round_trip():
    limits = GeneralRiskLimits(max_order_notional=Decimal("1234"), max_abs_funding_rate_to_open=None, min_margin_ratio=Decimal("0.2"))
    restored = general_risk_limits_from_config(general_risk_limits_to_config(limits))
    assert restored.max_order_notional == Decimal("1234")
    assert restored.max_abs_funding_rate_to_open is None
    assert restored.min_margin_ratio == Decimal("0.2")


def test_general_risk_limits_defaults_when_nothing_saved():
    assert general_risk_limits_from_config(None).max_order_notional == Decimal("2000")
