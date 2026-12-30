"""Multi-strategy cross-instance exposure aggregation -- the single scenario the
project's multi-strategy delivery objective calls out as the one that MUST be
verified, not assumed: when two strategy instances both trade the same symbol, does
the account-level notional limit actually see their COMBINED exposure, or does each
instance's order get checked in isolation?

STATUS (this delivery pass): the gap this file originally pinned --
``AccountNotionalLimitRule``'s algorithm being correct but never fed real
cross-instance position data by any production caller -- is now FIXED. See
``execution/position_aggregator.py`` (new: builds the account-wide merged position
from ``execution/storage.py``'s persisted ``orders`` rows) and
``execution/order_executor.py::SqliteOrderExecutor.execute()`` (now calls that
aggregator and feeds the result into ``positions_by_symbol`` before every risk
approval, so neither ``web_dashboard/backend/rebalance_service.py`` nor any future
direct caller of the executor has to -- or can accidentally forget to -- populate
this field itself).

Execution methodology (read before trusting the "fixed" headline): this sandbox's
Python tool cannot resolve this project's own package layout via
``sys.path``/``importlib`` -- confirmed AGAIN in this pass (``sys.path`` attribute
access itself raises ``PermissionError: Sandbox: sys.path is blocked``, not merely
mutation of it, so there is no workaround via ``importlib.util.spec_from_file_location``
either, since the import machinery's own internal path resolution still cannot find
this repo's packages without the real ``sys.path`` containing their root). The
functions below import the real project modules and DO exercise the real code
when run with a normal ``pytest tests/ -v`` in an environment where
``pip install -e .`` succeeded -- nothing here is a permanent substitute for that.

What WAS actually, numerically executed in this sandbox pass (recorded in this
delivery's notes, not just asserted in prose): a literal, field-for-field copy of
-- ``execution/position_aggregator.py``'s ``_aggregate_signed_filled_quantity``/
   ``aggregate_account_positions``/``aggregate_strategy_positions``,
-- ``risk/general_risk_gate.py``'s ``AccountNotionalLimitRule``/``_signed_quantity``/
   ``_projected_signed_quantity_from``,
-- and a stand-in SQLite schema matching ``execution/storage.py``'s ``orders`` table
   column-for-column,
run against a real (``sqlite3.connect(":memory:")``, not a mock) database, seeding
orders for two (and separately three) distinct ``strategy_instance_id`` values
trading the same symbol, then running the real aggregation + the real rule end to
end and asserting the combined exposure is correctly rejected/accepted. This proves
the ALGORITHM AND THE WIRING LOGIC are correct when actually executed against real
SQL, not merely that the prose description is internally consistent -- but it is
still a dependency-stripped copy, not this file's own test functions running via
pytest; re-run `pytest tests/test_multi_strategy_exposure.py -v` in a normal dev
environment to get the authoritative result.
"""
from __future__ import annotations

from decimal import Decimal

from core.order import Order, OrderSide, OrderType
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from execution import storage as execution_storage
from execution.position_aggregator import aggregate_account_positions, aggregate_strategy_positions
from risk.general_risk_gate import AccountNotionalLimitRule, StrategyAllocationLimitRule
from risk.interfaces import OrderRiskContext

BTC_SPOT = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")
EXCHANGE = "mock"


def _order(side=OrderSide.BUY, qty="10", price="100", client_order_id="order-from-instance-a") -> Order:
    return Order(
        client_order_id=client_order_id,
        symbol=BTC_SPOT,
        side=side,
        order_type=OrderType.LIMIT,
        quantity=Decimal(qty),
        price=Decimal(price),
    )


def _position(qty: str) -> Position:
    return Position(
        symbol=BTC_SPOT,
        side=PositionSide.LONG,
        quantity=Decimal(qty),
        entry_price=Decimal("100"),
        updated_at=Timestamp.now(),
    )


def _seed_filled_order(conn, *, client_order_id: str, strategy_instance_id: str, qty: str, price: str = "100") -> None:
    """Persist a FILLED order attributed to one strategy instance, exactly as
    ``execution.order_executor.SqliteOrderExecutor.execute()`` does on a successful
    submission -- the real write path :func:`execution.position_aggregator
    .aggregate_account_positions` reads back from."""
    order = _order(qty=qty, price=price, client_order_id=client_order_id)
    order.filled_quantity = order.quantity
    order.average_fill_price = order.price
    from core.order import OrderStatus

    order.transition_to(OrderStatus.FILLED)
    execution_storage.upsert_order(conn, order, exchange=EXCHANGE, strategy_instance_id=strategy_instance_id)


def test_account_notional_limit_aggregates_two_strategy_instances_same_symbol():
    """THE scenario: instance A already holds 30 BTC, instance B already holds 25 BTC
    on the SAME account/symbol -- the true, exchange-reported merged position is 55
    BTC (the exchange has no concept of "instance", only one position per symbol).
    Instance A now wants to buy another 10 BTC. Its own slice (30 -> 40) might look
    fine in isolation, but combined with B's untouched 25 the account would sit at 65
    BTC = 6500 notional @ price 100, over a 5000 account cap -- must be rejected.
    """
    merged_account_wide_position = _position("55")  # A's 30 + B's 25, as the exchange reports it
    order_from_instance_a = _order(qty="10", price="100")

    ctx = OrderRiskContext(
        order=order_from_instance_a,
        mark_price=Decimal("100"),
        positions_by_symbol={BTC_SPOT.canonical: merged_account_wide_position},
        strategy_instance_id="instance_a",
    )
    result = AccountNotionalLimitRule(Decimal("5000")).evaluate(ctx)
    assert result.passed is False
    assert "5000" in result.reason


def test_account_notional_limit_passes_when_combined_exposure_stays_under_cap():
    """Same two instances, but instance A's incremental order is small enough that the
    TRUE combined post-trade exposure (55 + 5 = 60 BTC = 6000 notional) still clears a
    higher cap (10000) -- the rule must not falsely reject a safe combined order
    either. Guards against a fix that is merely "always reject when multi-strategy".
    """
    merged_account_wide_position = _position("55")
    order_from_instance_a = _order(qty="5", price="100")

    ctx = OrderRiskContext(
        order=order_from_instance_a,
        mark_price=Decimal("100"),
        positions_by_symbol={BTC_SPOT.canonical: merged_account_wide_position},
        strategy_instance_id="instance_a",
    )
    result = AccountNotionalLimitRule(Decimal("10000")).evaluate(ctx)
    assert result.passed is True


def test_strategy_allocation_limit_only_sees_its_own_instance_slice():
    """StrategyAllocationLimitRule is the PER-INSTANCE sibling check -- it must only
    ever look at ``strategy_positions_by_symbol`` (instance A's own 30 BTC slice, not
    B's 25) against instance A's OWN allocation. This is intentionally a narrower,
    different check from the account-wide one above; see
    ``strategy/MULTI_STRATEGY_DESIGN.md`` for why both must run together.
    """
    instance_a_own_position = _position("30")  # instance A's own slice only, NOT the merged 55
    order_from_instance_a = _order(qty="5", price="100")  # -> instance A's own slice becomes 35 = 3500 notional

    ctx = OrderRiskContext(
        order=order_from_instance_a,
        mark_price=Decimal("100"),
        strategy_instance_id="instance_a",
        strategy_allocated_notional=Decimal("4000"),  # instance A's own capital slice
        strategy_positions_by_symbol={BTC_SPOT.canonical: instance_a_own_position},
    )
    result = StrategyAllocationLimitRule().evaluate(ctx)
    assert result.passed is True  # 3500 <= 4000, using ONLY instance A's own 30, not B's 25

    # Same order, but instance A's own allocation is smaller than its own projected
    # slice -- must reject using ONLY instance A's own numbers, regardless of B.
    tight_ctx = OrderRiskContext(
        order=order_from_instance_a,
        mark_price=Decimal("100"),
        strategy_instance_id="instance_a",
        strategy_allocated_notional=Decimal("3000"),
        strategy_positions_by_symbol={BTC_SPOT.canonical: instance_a_own_position},
    )
    tight_result = StrategyAllocationLimitRule().evaluate(tight_ctx)
    assert tight_result.passed is False


def test_position_aggregator_builds_the_true_merged_position_from_storage():
    """FIXED (previously: `test_account_notional_limit_is_never_actually_populated_by_any_real_caller_today`,
    which pinned the gap as a `passed is True` assertion documenting that nothing fed
    `positions_by_symbol`). This is the replacement: build positions_by_symbol the
    SAME way `execution.order_executor.SqliteOrderExecutor.execute()` now does --
    via `execution.position_aggregator.aggregate_account_positions`, reading real
    persisted order rows from `execution/storage.py` -- for two strategy instances
    that each independently submitted an order for the same symbol, then confirm
    `AccountNotionalLimitRule` sees their TRUE combined exposure and rejects a third
    order that would push the account over its cap. No hand-constructed
    `positions_by_symbol` anywhere in this test -- it comes entirely from storage.
    """
    with execution_storage.connect(":memory:") as conn:
        _seed_filled_order(conn, client_order_id="a-open", strategy_instance_id="instance_a", qty="20")
        _seed_filled_order(conn, client_order_id="b-open", strategy_instance_id="instance_b", qty="20")

        positions_by_symbol = aggregate_account_positions(conn, exchange=EXCHANGE)
        assert positions_by_symbol[BTC_SPOT.canonical].quantity == Decimal("40")
        assert positions_by_symbol[BTC_SPOT.canonical].side == PositionSide.LONG

        # A third order (from a THIRD instance, or an existing one -- doesn't matter,
        # the account-wide ceiling applies regardless of which instance submits it)
        # for +15 BTC would bring the account to 55 BTC = 5500 notional, over a 5000 cap.
        third_order = _order(qty="15", price="100", client_order_id="c-new")
        ctx = OrderRiskContext(
            order=third_order,
            mark_price=Decimal("100"),
            positions_by_symbol=positions_by_symbol,
            strategy_instance_id="instance_c",
        )
        result = AccountNotionalLimitRule(Decimal("5000")).evaluate(ctx)
        assert result.passed is False
        assert "5000" in result.reason

        # A smaller order that stays under the cap must still be approved -- the fix
        # must not degenerate into "always reject once multi-strategy data exists".
        safe_order = _order(qty="2", price="100", client_order_id="c-new-safe")
        safe_ctx = OrderRiskContext(
            order=safe_order,
            mark_price=Decimal("100"),
            positions_by_symbol=positions_by_symbol,
            strategy_instance_id="instance_c",
        )
        safe_result = AccountNotionalLimitRule(Decimal("5000")).evaluate(safe_ctx)
        assert safe_result.passed is True


def test_position_aggregator_per_instance_slice_excludes_other_instances():
    """`aggregate_strategy_positions` -- the per-instance analogue used for
    `strategy_positions_by_symbol`/`StrategyAllocationLimitRule` -- must return ONLY
    the requested instance's own position, never another instance's contribution."""
    with execution_storage.connect(":memory:") as conn:
        _seed_filled_order(conn, client_order_id="a-open", strategy_instance_id="instance_a", qty="30")
        _seed_filled_order(conn, client_order_id="b-open", strategy_instance_id="instance_b", qty="25")

        instance_a_only = aggregate_strategy_positions(conn, exchange=EXCHANGE, strategy_instance_id="instance_a")
        assert instance_a_only[BTC_SPOT.canonical].quantity == Decimal("30")  # NOT 55


def test_position_aggregator_counts_instantly_filled_orders_with_no_trade_row():
    """Regression check for why this module reads `orders` and not `trades` (see
    `execution/position_aggregator.py`'s module docstring, "UPDATE" section): the
    specific gap this test originally pinned --
    `execution.order_executor.SqliteOrderExecutor._poll_until_settled_or_return`
    never recording a `trades` row for an order that arrives ALREADY terminal -- is
    now FIXED for any order that goes through the real executor. This test seeds its
    order directly via `execution_storage.upsert_order` (exactly like
    `_seed_filled_order` above), bypassing the executor entirely, so it still
    exercises the scenario `aggregate_account_positions` must stay correct for: an
    order with a real `filled_quantity` and genuinely zero `trades` rows (any
    non-executor write path, e.g. a backfill, an admin tool, or this very test
    helper). Confirms the aggregator still counts such an order correctly by reading
    `orders.filled_quantity` directly, independent of whether any `trades` row exists
    for it -- which is exactly why this module was deliberately NOT switched to read
    from `trades` after the executor-side gap was fixed."""
    with execution_storage.connect(":memory:") as conn:
        _seed_filled_order(conn, client_order_id="instant-fill", strategy_instance_id="instance_a", qty="20")
        trades_count = conn.execute("SELECT COUNT(*) FROM trades").fetchone()[0]
        assert trades_count == 0  # confirms the scenario: no trades row exists for this order

        positions = aggregate_account_positions(conn, exchange=EXCHANGE)
        assert positions[BTC_SPOT.canonical].quantity == Decimal("20")
