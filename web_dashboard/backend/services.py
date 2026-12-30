"""Business logic for every dashboard endpoint: reads, target-vs-actual diffing,
and the two-step (preview/confirm) rebalance and strategy-parameter flows.

Design notes
------------
* Positions/balances come from the ``account_snapshots`` table's latest row
  per exchange. ``execution.reconciliation.Reconciler.reconcile_once()`` is
  that table's writer (see execution/README.md "Reconciliation" and
  web_dashboard/README.md §7 for the fuller write-up) -- it persists one row
  per pass using the exact same raw-``sqlite3`` schema this module reads, so
  a row written by the execution layer is immediately visible here with no
  translation step. The precondition this creates: **at least one
  ``reconcile_once()`` pass must have run for an exchange** before these
  endpoints have anything to show for it; until then they correctly report
  "no data yet" rather than fabricating numbers.
* The expected JSON shape of one row's ``positions_json``/``balances_json``
  is a plain list of dicts whose keys are exactly the field names of
  ``core.position.Position`` / ``core.balance.Balance`` (with ``Symbol``
  flattened to ``exchange``/``base``/``quote``/``market_type``/
  ``native_symbol``) -- see :func:`_position_from_dict` /
  :func:`_balance_from_dict`. This is a JSON re-expression of those exact
  dataclasses, not a new schema.
* Reference prices for target-vs-actual diffing and for rebalance order
  sizing come from the most recent row in the ``trades`` table for that
  symbol (a real, already-executed fill is the most defensible proxy this
  dashboard has for "current price" without a live market-data feed) or,
  failing that, the position's own ``entry_price``. Both cases are labeled
  in the API response (``reference_price_source``) so the UI never
  presents a guess as if it were live market data.
"""
from __future__ import annotations

import sqlite3
from decimal import Decimal

from core.balance import Balance
from core.contract import MarginMode
from core.market_data import Tick, TickSide
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from strategy.interfaces import MarketSnapshot, PortfolioSnapshot, TargetPosition
from web_dashboard.backend import db, risk_service, strategy_registry


class RequestInvalidError(Exception):
    """A request/confirm payload is malformed or inconsistent -- a 4xx, not a risk rejection."""


# ---------------------------------------------------------------------------
# Symbol / position / balance (de)serialization -- JSON re-expression of
# exactly core.symbol.Symbol / core.position.Position / core.balance.Balance,
# see module docstring.
# ---------------------------------------------------------------------------


def _symbol_from_dict(d: dict) -> Symbol:
    if "base" not in d and "symbol_canonical" in d:
        # Legacy snapshots written before Symbol was flattened into columns
        # used a plain "exchange:BASE/QUOTE:MARKET_TYPE" string.
        exchange, pair, market_type = str(d["symbol_canonical"]).split(":")
        base, quote = pair.split("/")
        return Symbol(
            base=base,
            quote=quote,
            market_type=MarketType(market_type),
            exchange=exchange,
            native_symbol=d.get("native_symbol", f"{base}{quote}"),
        )
    return Symbol(
        base=d["base"],
        quote=d["quote"],
        market_type=MarketType(d["market_type"]),
        exchange=d["exchange"],
        native_symbol=d.get("native_symbol", f"{d['base']}{d['quote']}"),
    )


def _position_from_dict(d: dict) -> Position:
    return Position(
        symbol=_symbol_from_dict(d),
        side=PositionSide(d.get("side", "LONG")),
        quantity=Decimal(str(d["quantity"])),
        entry_price=Decimal(str(d.get("entry_price", "0"))),
        updated_at=Timestamp.from_ms(int(d.get("updated_at_ms", 0))),
        unrealized_pnl=Decimal(str(d.get("unrealized_pnl", "0"))),
        realized_pnl=Decimal(str(d.get("realized_pnl", "0"))),
        leverage=Decimal(str(d["leverage"])) if d.get("leverage") is not None else None,
        margin_mode=MarginMode(d["margin_mode"]) if d.get("margin_mode") else None,
        liquidation_price=Decimal(str(d["liquidation_price"])) if d.get("liquidation_price") is not None else None,
        unrealized_funding=Decimal(str(d["unrealized_funding"])) if d.get("unrealized_funding") is not None else None,
    )


def _balance_from_dict(d: dict) -> Balance:
    return Balance(
        asset=d["asset"],
        free=Decimal(str(d["free"])),
        locked=Decimal(str(d.get("locked", "0"))),
        updated_at=Timestamp.from_ms(int(d.get("updated_at_ms", 0))),
    )


def _position_out(pos: Position) -> dict:
    return {
        "exchange": pos.symbol.exchange,
        "symbol_canonical": pos.symbol.canonical,
        "side": pos.side.value,
        "quantity": str(pos.quantity),
        "entry_price": str(pos.entry_price),
        "unrealized_pnl": str(pos.unrealized_pnl),
        "realized_pnl": str(pos.realized_pnl),
    }


def _balance_out(bal: Balance) -> dict:
    return {
        "asset": bal.asset,
        "free": str(bal.free),
        "locked": str(bal.locked),
        "total": str(bal.total),
    }


def _latest_snapshot(conn: sqlite3.Connection, exchange: str) -> dict | None:
    rows = db.list_account_snapshots(conn, exchange=exchange, limit=100000)
    if not rows:
        return None
    return rows[-1]


# ---------------------------------------------------------------------------
# Read-only: performance / positions / orders / trades / risk status / params
# ---------------------------------------------------------------------------


def get_performance(conn: sqlite3.Connection, exchange: str) -> dict:
    rows = db.list_account_snapshots(conn, exchange=exchange, limit=100000)
    points = []
    for row in rows:
        # Legacy snapshots (before execution/storage.py started persisting
        # entry_price/unrealized_pnl) would plot as a spurious 0-value step;
        # skip them so the position curve only shows comparable data.
        if row["positions_json"] and any("entry_price" not in p for p in row["positions_json"]):
            continue
        balances = [_balance_from_dict(b) for b in row["balances_json"]]
        positions = [_position_from_dict(p) for p in row["positions_json"]]
        # Equity approximation: cash balances at face value + each position's
        # notional at its OWN recorded entry_price (not a live mark price --
        # see module docstring). This intentionally does not attempt
        # cross-asset FX conversion; multi-quote-asset portfolios will be
        # under/over-stated. Flagged in `note` on every response.
        positions_value = sum((p.quantity * p.entry_price for p in positions), Decimal("0"))
        unrealized_pnl = sum((p.unrealized_pnl for p in positions), Decimal("0"))
        equity = sum((b.total for b in balances), Decimal("0")) + positions_value
        points.append(
            {
                "snapshot_at_ms": row["snapshot_at_ms"],
                "exchange": exchange,
                "equity": str(equity),
                "positions_value": str(positions_value),
                "unrealized_pnl": str(unrealized_pnl),
                "position_count": len(positions),
            }
        )
    return {
        "exchange": exchange,
        "points": points,
        "note": (
            "净值与持仓曲线为近似值：使用账户快照中记录的现金余额、持仓建仓价与未实现盈亏计算，"
            "未接入实时行情，也未做跨计价币种换算；account_snapshots 表由 "
            "execution.reconciliation.Reconciler.reconcile_once() 每次对账时自动写入一条快照，"
            "需至少成功对账一次后才会有数据。"
        ),
    }


def get_positions(conn: sqlite3.Connection, exchange: str) -> list[dict]:
    snap = _latest_snapshot(conn, exchange)
    if snap is None:
        return []
    return [_position_out(_position_from_dict(p)) for p in snap["positions_json"]]


def get_balances(conn: sqlite3.Connection, exchange: str) -> list[dict]:
    snap = _latest_snapshot(conn, exchange)
    if snap is None:
        return []
    return [_balance_out(_balance_from_dict(b)) for b in snap["balances_json"]]


def _reference_price(conn: sqlite3.Connection, symbol_canonical: str, fallback_entry_price: Decimal | None) -> tuple[Decimal | None, str]:
    row = conn.execute(
        # Skip non-positive prices: SqliteOrderExecutor records a fill whose price the
        # adapter did not report (e.g. a mock market order) as price 0, which is never a
        # usable reference price and would collapse every target quantity to zero.
        "SELECT price, timestamp_ms FROM trades WHERE symbol_canonical = ? AND CAST(price AS REAL) > 0 "
        "ORDER BY timestamp_ms DESC LIMIT 1",
        (symbol_canonical,),
    ).fetchone()
    if row is not None:
        return Decimal(str(row["price"])), "last_trade"
    if fallback_entry_price is not None:
        return fallback_entry_price, "position_entry_price"
    return None, "unavailable"


def get_target_vs_actual(conn: sqlite3.Connection, exchange: str) -> list[dict]:
    """Current positions vs. the registered strategy's target quantities, per symbol."""
    strategy = strategy_registry.load_strategy(conn)
    gate = risk_service.load_risk_gate(conn)

    snap = _latest_snapshot(conn, exchange)
    positions = [_position_from_dict(p) for p in snap["positions_json"]] if snap else []
    balances = [_balance_from_dict(b) for b in snap["balances_json"]] if snap else []
    positions_by_symbol = {p.symbol.canonical: p for p in positions}

    rows: list[dict] = []
    for symbol_canonical, weight in strategy.target_weights.items():
        current = positions_by_symbol.get(symbol_canonical)
        current_qty = current.quantity if current else Decimal("0")
        fallback_price = current.entry_price if current else None
        price, price_source = _reference_price(conn, symbol_canonical, fallback_price)

        if price is None:
            rows.append(
                {
                    "exchange": exchange,
                    "symbol_canonical": symbol_canonical,
                    "current_quantity": str(current_qty),
                    "target_quantity": "0",
                    "delta_quantity": "0",
                    "reference_price": None,
                    "reference_price_source": price_source,
                    "within_threshold": True,
                }
            )
            continue

        symbol = current.symbol if current else _symbol_from_dict(
            {"exchange": exchange, "base": symbol_canonical.split(":")[1].split("/")[0],
             "quote": symbol_canonical.split("/")[1].split(":")[0], "market_type": symbol_canonical.split(":")[-1]}
        )
        tick = Tick(symbol=symbol, timestamp=Timestamp.now(), price=price, quantity=Decimal("0"), side=TickSide.BUY, trade_id="reference")
        market = MarketSnapshot(symbol=symbol, latest_candle=None, latest_tick=tick, latest_orderbook=None)
        portfolio = PortfolioSnapshot(positions=tuple(positions), balances=tuple(balances))
        outputs = strategy.on_market_data(market, portfolio)
        target_qty = outputs[0].target_quantity if outputs and isinstance(outputs[0], TargetPosition) else Decimal("0")

        delta = target_qty - current_qty
        within = True
        if target_qty != 0:
            within = (abs(delta) / abs(target_qty)) <= strategy.rebalance_threshold_pct
        elif delta != 0:
            within = False

        rows.append(
            {
                "exchange": exchange,
                "symbol_canonical": symbol_canonical,
                "current_quantity": str(current_qty),
                "target_quantity": str(target_qty),
                "delta_quantity": str(delta),
                "reference_price": str(price),
                "reference_price_source": price_source,
                "within_threshold": within,
            }
        )
    return rows


def get_orders(conn: sqlite3.Connection, limit: int = 100) -> list[dict]:
    rows = db.list_orders(conn, limit=limit)
    for row in rows:
        row["reduce_only"] = bool(row["reduce_only"])
    return rows


def get_trades(conn: sqlite3.Connection, limit: int = 100) -> list[dict]:
    rows = db.list_trades(conn, limit=limit)
    for row in rows:
        row["is_maker"] = bool(row["is_maker"])
    return rows


def get_risk_status(conn: sqlite3.Connection) -> dict:
    gate = risk_service.load_risk_gate(conn)
    return {
        "trading_halted": gate.limits.trading_halted,
        "realized_pnl_today": str(gate.state.realized_pnl_today),
        "unrealized_pnl_today": str(gate.state.unrealized_pnl_today),
        "daily_loss_limit": str(gate.limits.daily_loss_limit),
        "last_rejection_reason": gate.state.last_rejection_reason,
        "last_rejection_at_ms": gate.state.last_rejection_at_ms,
        "rejection_count_today": gate.state.rejection_count_today,
        "limits": {
            "max_order_notional": str(gate.limits.max_order_notional),
            "max_total_rebalance_notional": str(gate.limits.max_total_rebalance_notional),
            "max_orders_per_rebalance": gate.limits.max_orders_per_rebalance,
            "trading_halted": gate.limits.trading_halted,
        },
    }


def get_strategy_params(conn: sqlite3.Connection) -> dict:
    strategy = strategy_registry.load_strategy(conn)
    schema = strategy.get_param_schema()
    current = strategy.get_params()
    out = []
    for spec in schema:
        out.append(
            {
                "name": spec.name,
                "value_type": spec.value_type,
                "current_value": str(current.get(spec.name, spec.default)),
                "default_value": str(spec.default),
                "description": spec.description,
                "min_value": str(spec.min_value) if spec.min_value is not None else None,
                "max_value": str(spec.max_value) if spec.max_value is not None else None,
            }
        )
    return {"strategy_name": strategy_registry.STRATEGY_NAME, "params": out}
