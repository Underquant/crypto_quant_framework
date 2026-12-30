"""Account-level, cross-strategy-instance position aggregation.

Why this module exists
-----------------------
``risk.general_risk_gate.AccountNotionalLimitRule`` (see that module's and
``risk/interfaces.py``'s ``OrderRiskContext.positions_by_symbol`` docstrings) is
documented to require the TRUE, exchange-reported, account-wide MERGED position per
symbol -- summed across every strategy instance trading that account, because the
real exchange has exactly one position per symbol regardless of how many internal
strategies contributed orders to it. The rule's own arithmetic was already correct
and already covered by ``tests/test_multi_strategy_exposure.py`` -- but, per
``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a72.3/\u00a75, every real production call site
that constructs a ``RiskApprovalContext``/``OrderRiskContext``
(``web_dashboard/backend/rebalance_service.py``, ``observability/diagnostics.py``)
left ``positions_by_symbol`` empty, so the rule never actually saw cross-instance
exposure on any real execution path. This module is the fix: it builds
``positions_by_symbol`` (and the per-instance ``strategy_positions_by_symbol``) FROM
``execution/storage.py``'s persisted data, so a caller never has to assemble this by
hand again -- see ``execution/order_executor.py``'s ``SqliteOrderExecutor.execute()``,
which now calls this module before every risk approval.

Why ``orders.filled_quantity``, not the ``trades`` table
---------------------------------------------------------
The more "obvious" source for per-fill position reconstruction would be the
``trades`` table (``execution_storage.insert_trade``) -- it already carries
``strategy_instance_id`` and one row per observed fill delta. It was NOT used here,
for a concrete, confirmed reason: ``execution.order_executor.SqliteOrderExecutor
._poll_until_settled_or_return`` only calls ``_record_fill_delta`` (the function that
writes a ``trades`` row) from inside its polling loop, for a fill *observed while
polling* an order that was not already terminal the moment this function received
it. An order that fills immediately and is handed to that function already in a
terminal state -- which is exactly what ``MockTradingAdapter.place_order`` does by
default when no ``partial_fill_ratio`` fault is configured, i.e. the common case
exercised by most of this project's own tests -- takes the function's very first
``if current.is_terminal: return ...`` branch and gets **no** ``trades`` row at all,
even though ``orders.filled_quantity`` was correctly set to the full quantity by the
``upsert_order`` call made just before. Aggregating from ``trades`` would therefore
silently under-count exactly the scenario this delivery exists to fix. ``orders``,
by contrast, is unconditionally upserted for every submission outcome -- success,
partial fill, rejection, timeout, or ambiguous state -- per ``upsert_order``'s own
docstring ("must be called after *every* submission attempt ... regardless of
outcome"), so it is the only source in ``execution/storage.py`` that is reliably
populated in every case this module needs to cover. This is a related, pre-existing
gap in ``_poll_until_settled_or_return`` (immediate terminal fills never get a
``trades`` row), noted here because it directly motivated this choice, but fixing
that function's own trade-recording behavior is out of scope for this delivery --
see ``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a75 for where it is now recorded as a
known limitation.

UPDATE (``trades`` gap now fixed -- data source deliberately UNCHANGED)
-------------------------------------------------------------------------
``SqliteOrderExecutor._poll_until_settled_or_return`` has since been fixed (see that
function's own docstring and ``execution/README.md``): an order that arrives already
terminal, or already carrying a nonzero ``filled_quantity`` before any polling
happens, now gets a synthetic ``trades`` row for that amount too, not only for deltas
observed during polling. So the specific gap described above -- "the common,
immediate-fill case produces zero ``trades`` rows" -- no longer exists for any order
that went through ``SqliteOrderExecutor.execute()``.

This module was deliberately **NOT** switched to read from ``trades`` instead of
``orders``, for a different, still-valid reason: ``orders`` is upserted
**unconditionally**, for every outcome, by every known and any future write path
(``upsert_order``'s own docstring: "must be called after *every* submission attempt
... regardless of outcome") -- including this project's own test helpers (e.g.
``tests/test_multi_strategy_exposure.py``'s ``_seed_filled_order``, which persists a
``FILLED`` order via ``upsert_order`` directly and deliberately writes **no**
``trades`` row, to exercise exactly this module's independence from that table) and
any other code that is not the full ``SqliteOrderExecutor.execute()`` pipeline. A
``trades``-primary aggregation would silently under-count account-wide exposure for
any such order, which is precisely the failure mode this module exists to prevent for
a safety-critical rule (``risk.general_risk_gate.AccountNotionalLimitRule``). Since
``orders`` remains the strictly more complete, unconditionally-populated source --
and fixing the ``trades`` gap removed the one concrete reason ``trades`` might have
looked more "natural" for this -- there is no correctness benefit to switching, and a
real regression risk (a future or non-executor write path silently excluded from
aggregation) in doing so. This module's data source is therefore intentionally left
unchanged by that fix; this decision is also recorded in
``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a75.

Net position, not separate long/short buckets
-------------------------------------------------
Positions are aggregated to ONE net signed quantity per symbol (BUY fills add,
SELL fills subtract), matching exactly what a real spot/perpetual exchange reports
for one account on one symbol (a single ``Position`` with one ``side``), and exactly
what ``core.position.Position``/``AccountNotionalLimitRule._signed_quantity`` already
assume (``Position.side`` is one of LONG/SHORT/FLAT, not two independent long and
short magnitudes). Tracking separate gross long/short buckets per symbol would not
match the single-position-per-symbol reality this rule is designed to guard, and
``AccountNotionalLimitRule`` has no notion of "gross" exposure to compare against a
cap expressed in net notional terms.

Fails CLOSED
------------
Every function here either returns a (possibly empty) dict or raises -- it never
silently swallows a query failure into "no positions" (which would look identical to
"account genuinely flat" to a caller and defeat the entire point of this module).
``execution/order_executor.py`` treats any exception from this module as a reason to
reject the order outright, exactly like any other "cannot evaluate, so refuse"
branch in ``risk/general_risk_gate.py``.
"""
from __future__ import annotations

import sqlite3
from decimal import Decimal, InvalidOperation

from core.order import OrderSide
from core.position import Position, PositionSide
from core.timestamp import Timestamp
from execution import storage as execution_storage


def _side_sign(side_value: str) -> Decimal:
    return Decimal("1") if side_value == OrderSide.BUY.value else Decimal("-1")


def _aggregate_signed_filled_quantity(
    conn: sqlite3.Connection,
    *,
    exchange: str,
    strategy_instance_id: str | None = None,
) -> dict[str, dict]:
    """Group every persisted ``orders`` row for ``exchange`` (optionally restricted to
    one ``strategy_instance_id``) by ``symbol_canonical`` and sum signed
    ``filled_quantity`` (BUY +, SELL -). Returns, per symbol canonical, the net signed
    quantity plus the most-recently-updated row's price (for an approximate
    ``Position.entry_price`` -- see :func:`_to_position`; never relied on by
    ``AccountNotionalLimitRule`` itself, which only reads ``side``/``quantity``).
    """
    query = (
        "SELECT symbol_canonical, side, filled_quantity, price, average_fill_price, updated_at_ms "
        "FROM orders WHERE exchange = ?"
    )
    params: list = [exchange]
    if strategy_instance_id is not None:
        query += " AND strategy_instance_id = ?"
        params.append(strategy_instance_id)

    rows = conn.execute(query, params).fetchall()

    by_symbol: dict[str, dict] = {}
    for row in rows:
        raw_filled = row["filled_quantity"]
        try:
            filled = Decimal(raw_filled) if raw_filled is not None else Decimal("0")
        except InvalidOperation as exc:
            raise ValueError(
                f"risk: 订单表中 symbol={row['symbol_canonical']!r} 的 filled_quantity={raw_filled!r} "
                "无法解析为十进制数，无法计算账户级合并持仓，保守拒绝。"
            ) from exc
        if filled == 0:
            continue
        canonical = row["symbol_canonical"]
        signed = _side_sign(row["side"]) * filled
        entry = by_symbol.setdefault(
            canonical, {"net_qty": Decimal("0"), "last_price": None, "last_updated_ms": -1}
        )
        entry["net_qty"] += signed
        price_text = row["average_fill_price"] or row["price"]
        updated_at_ms = row["updated_at_ms"] or 0
        if price_text is not None and updated_at_ms >= entry["last_updated_ms"]:
            entry["last_price"] = Decimal(price_text)
            entry["last_updated_ms"] = updated_at_ms
    return by_symbol


def _to_position(canonical: str, data: dict, *, exchange: str) -> Position:
    symbol = execution_storage._symbol_from_canonical(canonical, exchange)
    net_qty: Decimal = data["net_qty"]
    if net_qty > 0:
        side = PositionSide.LONG
    elif net_qty < 0:
        side = PositionSide.SHORT
    else:
        side = PositionSide.FLAT
    last_updated_ms = data["last_updated_ms"]
    updated_at = Timestamp.from_ms(last_updated_ms) if last_updated_ms and last_updated_ms > 0 else Timestamp.now()
    last_price = data["last_price"]
    return Position(
        symbol=symbol,
        side=side,
        quantity=abs(net_qty),
        # Best-effort "last known traded price" for this symbol, NOT a true
        # volume-weighted average cost basis. AccountNotionalLimitRule/
        # StrategyAllocationLimitRule never read this field -- they always price
        # exposure from context.mark_price/reference_price(s)_by_symbol, supplied
        # separately by the caller. Documented here so nothing downstream mistakes
        # this for a real entry-price/PnL figure.
        entry_price=last_price if last_price is not None else Decimal("0"),
        updated_at=updated_at,
    )


def aggregate_account_positions(conn: sqlite3.Connection, *, exchange: str) -> dict[str, Position]:
    """The account-wide, cross-strategy-instance MERGED position per symbol -- what
    ``risk.general_risk_gate.AccountNotionalLimitRule`` requires in
    ``OrderRiskContext.positions_by_symbol``/``RiskApprovalContext.positions_by_symbol``:
    the true combined exposure summed across every strategy instance (including
    legacy orders with ``strategy_instance_id IS NULL``) that has ever traded this
    ``exchange`` through ``execution.order_executor.SqliteOrderExecutor``.

    Raises whatever the underlying query/parsing raises rather than returning an
    empty dict on failure -- see module docstring's "fails CLOSED" section.
    """
    grouped = _aggregate_signed_filled_quantity(conn, exchange=exchange)
    return {canonical: _to_position(canonical, data, exchange=exchange) for canonical, data in grouped.items()}


def aggregate_strategy_positions(
    conn: sqlite3.Connection, *, exchange: str, strategy_instance_id: str
) -> dict[str, Position]:
    """ONE strategy instance's own position slice only -- for
    ``OrderRiskContext.strategy_positions_by_symbol``/``RiskApprovalContext
    .strategy_positions_by_symbol`` (``risk.general_risk_gate.StrategyAllocationLimitRule``).
    Never a substitute for :func:`aggregate_account_positions` -- see that
    function's and ``StrategyAllocationLimitRule``'s own docstrings for why
    conflating the two would silently under-count combined cross-instance exposure.
    """
    grouped = _aggregate_signed_filled_quantity(conn, exchange=exchange, strategy_instance_id=strategy_instance_id)
    return {canonical: _to_position(canonical, data, exchange=exchange) for canonical, data in grouped.items()}
