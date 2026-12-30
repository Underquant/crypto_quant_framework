"""SQLite persistence for the execution layer: orders, trades, account snapshots,
reconciliation log, and the shared key/value config table.

Why raw ``sqlite3`` and not ``storage.sqlite_models`` (SQLAlchemy)
-------------------------------------------------------------------
``storage/sqlite_models.py`` defines the canonical ORM schema for this project, and
``web_dashboard/backend/db.py`` already made the deliberate choice to talk to the same
database file with the standard-library ``sqlite3`` module instead of importing
SQLAlchemy, specifically so that module can run and be tested in environments where
SQLAlchemy isn't installed (see that file's own docstring). This module makes the exact
same choice for the same reason, confirmed directly while building this delivery: the
sandbox used to write and exercise this code does not have ``sqlalchemy`` importable at
all (``ModuleNotFoundError: No module named 'sqlalchemy'``) -- so any execution-layer
code that imported it could not have been run or tested here, full stop.

The table layouts below intentionally match ``storage/sqlite_models.py``'s
``orders``/``trades``/``account_snapshots``/``config`` tables column-for-column (and
``web_dashboard/backend/db.py``'s own ``CREATE TABLE`` statements, which already match
them) so this module and ``web_dashboard`` read and write the *same rows in the same
SQLite file* without needing to share an ORM import. ``ensure_schema`` uses
``CREATE TABLE IF NOT EXISTS`` throughout, so calling it against a database
``web_dashboard/backend/db.py`` (or Alembic) already initialized is a no-op for those
tables.

New in this module (not present in ``storage/sqlite_models.py`` or
``web_dashboard/backend/db.py``): ``reconciliation_log``, an append-only table of
``execution.reconciliation.Reconciler.reconcile_once()`` findings.
"""
from __future__ import annotations

import json
import sqlite3
from collections.abc import Iterator
from contextlib import contextmanager
from decimal import Decimal
from pathlib import Path

from core.balance import Balance
from core.order import Order, OrderSide, OrderType
from core.position import Position
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from core.trade import Trade

_SCHEMA = """
CREATE TABLE IF NOT EXISTS orders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    client_order_id TEXT NOT NULL UNIQUE,
    exchange_order_id TEXT,
    exchange TEXT NOT NULL,
    symbol_canonical TEXT NOT NULL,
    side TEXT NOT NULL,
    order_type TEXT NOT NULL,
    status TEXT NOT NULL,
    quantity TEXT NOT NULL,
    price TEXT,
    filled_quantity TEXT NOT NULL DEFAULT '0',
    average_fill_price TEXT,
    reduce_only INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    rejection_reason TEXT
);
CREATE INDEX IF NOT EXISTS ix_orders_symbol_canonical ON orders(symbol_canonical);
CREATE INDEX IF NOT EXISTS ix_orders_status ON orders(status);

-- Added for execution/position_aggregator.py: every risk approval now aggregates
-- ALL orders for `exchange` (optionally filtered to one strategy_instance_id) to
-- build the account-wide/per-instance merged position before every order
-- submission (see execution/order_executor.py) -- these keep that lookup indexed
-- rather than a full table scan as the orders table grows.
CREATE INDEX IF NOT EXISTS ix_orders_exchange ON orders(exchange);
-- NOTE: the matching ix_orders_strategy_instance_id index is intentionally NOT created
-- here. On a brand-new database this CREATE TABLE IF NOT EXISTS above does not yet
-- include the strategy_instance_id column (it is added after the fact by
-- _ensure_strategy_instance_columns, below, for backward compatibility with
-- databases created before multi-strategy support existed) -- an index referencing
-- it here, in the same executescript() call that creates the table, fails outright
-- with "no such column: strategy_instance_id" on every fresh database (confirmed
-- directly: this broke `ensure_schema()` unconditionally before this fix, so no
-- caller could ever open a fresh db -- see this module's own test verification notes
-- in execution/README.md). _ensure_strategy_instance_columns() creates this same
-- index itself, safely, only after confirming the column exists.

CREATE TABLE IF NOT EXISTS trades (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    trade_id TEXT NOT NULL UNIQUE,
    client_order_id TEXT NOT NULL,
    exchange_order_id TEXT,
    exchange TEXT NOT NULL,
    symbol_canonical TEXT NOT NULL,
    side TEXT NOT NULL,
    price TEXT NOT NULL,
    quantity TEXT NOT NULL,
    fee TEXT NOT NULL,
    fee_asset TEXT NOT NULL,
    is_maker INTEGER NOT NULL,
    timestamp_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_trades_timestamp_ms ON trades(timestamp_ms);

CREATE TABLE IF NOT EXISTS account_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    exchange TEXT NOT NULL,
    snapshot_at_ms INTEGER NOT NULL,
    balances_json TEXT NOT NULL,
    positions_json TEXT NOT NULL,
    UNIQUE(exchange, snapshot_at_ms)
);
CREATE INDEX IF NOT EXISTS ix_account_snapshots_exchange ON account_snapshots(exchange);

CREATE TABLE IF NOT EXISTS config (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS reconciliation_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    exchange TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    discrepancies_json TEXT NOT NULL,
    discrepancy_count INTEGER NOT NULL,
    triggered_halt INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS ix_reconciliation_log_at_ms ON reconciliation_log(at_ms);

CREATE TABLE IF NOT EXISTS strategy_instances (
    instance_id TEXT PRIMARY KEY,
    strategy_name TEXT NOT NULL,
    exchange TEXT NOT NULL,
    symbols_json TEXT NOT NULL,
    params_json TEXT NOT NULL,
    notional_allocation TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_strategy_instances_exchange ON strategy_instances(exchange);
"""


def ensure_schema(conn: sqlite3.Connection) -> None:
    conn.executescript(_SCHEMA)
    conn.commit()
    _ensure_strategy_instance_columns(conn)


def _ensure_strategy_instance_columns(conn: sqlite3.Connection) -> None:
    """Add the ``strategy_instance_id`` attribution column to ``orders``/``trades`` on
    a database that was created before multi-strategy support existed. ``ALTER TABLE
    ... ADD COLUMN`` is not expressible as ``IF NOT EXISTS`` in SQLite, so this probes
    each table's existing columns first and only runs the ``ALTER`` when the column is
    genuinely missing -- safe to call on every ``ensure_schema()`` invocation,
    including against a database multi-strategy code has already migrated."""
    for table in ("orders", "trades"):
        cols = {row[1] for row in conn.execute(f"PRAGMA table_info({table})").fetchall()}
        if "strategy_instance_id" not in cols:
            conn.execute(f"ALTER TABLE {table} ADD COLUMN strategy_instance_id TEXT")
    # Only safe to create now that both tables are confirmed to have the column
    # (either just added above, or already present on a previously-migrated db).
    conn.execute("CREATE INDEX IF NOT EXISTS ix_orders_strategy_instance_id ON orders(strategy_instance_id)")
    conn.commit()


@contextmanager
def connect(sqlite_path: Path | str, *, immediate: bool = False) -> Iterator[sqlite3.Connection]:
    """Open a connection with row access by column name, schema ensured, WAL enabled.

    ``PRAGMA journal_mode=WAL`` is issued immediately after connecting, on every
    call to this function (not once at process startup) -- see
    ``web_dashboard/backend/db.py``'s ``connect()`` docstring (this module's twin,
    same reasoning applies verbatim) and ``observability/REALTIME_ANALYSIS.md``
    §"修复后对比" for why that is the correct place to put it and what was
    actually confirmed about WAL's persistence-across-connections behavior. For a
    ``:memory:`` database (which THIS module's ``connect()`` explicitly supports,
    see the branch below) the PRAGMA is a safe no-op reporting back ``memory``.

    ``immediate=True`` additionally issues ``BEGIN IMMEDIATE`` right after opening,
    before the caller does anything else -- see
    ``execution/order_executor.py``'s ``ExecutorConfig.serialize_cross_instance`` and
    ``strategy/MULTI_STRATEGY_DESIGN.md`` "并发/TOCTOU" section for exactly what this
    does and does not guarantee, in particular under WAL mode (readers on OTHER
    connections do NOT block on this -- WAL's whole point is concurrent readers; only
    a second WRITER is blocked). In short: SQLite only ever allows one writer
    transaction at a time regardless of journal mode, so wrapping "read live
    positions, run the risk gate, persist the first outcome" inside one such
    transaction serializes that whole sequence across every process/thread/strategy
    instance sharing this database file, closing the race where two concurrent risk
    checks could both read pre-trade state and both pass. The transaction started here
    ends at this call's first ``conn.commit()`` (every write helper in this module
    already commits immediately after writing) -- callers relying on this for
    serialization must do their risk-check-and-first-persist before any other,
    unrelated commit.

    IMPORTANT: never ``await`` network I/O while that transaction is open -- it would
    hold the database-wide write lock for the duration of the call.
    ``execution/order_executor.py`` therefore no longer uses ``immediate=True``; it
    issues ``BEGIN IMMEDIATE`` itself around its synchronous risk-check section and
    commits a write-ahead NEW draft row before awaiting ``place_order``.
    """
    path = Path(sqlite_path)
    if str(path) != ":memory:":
        path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(path))
    conn.execute("PRAGMA journal_mode=WAL")
    conn.row_factory = sqlite3.Row
    try:
        ensure_schema(conn)
        if immediate:
            conn.isolation_level = None  # autocommit mode: WE control BEGIN explicitly
            conn.execute("BEGIN IMMEDIATE")
        yield conn
    finally:
        conn.close()


def _symbol_from_canonical(canonical: str, exchange: str) -> Symbol:
    """Inverse of ``Symbol.canonical`` (``f"{exchange}:{base}/{quote}:{market_type}"``).

    ``native_symbol`` cannot be recovered from the canonical string alone (it is the
    exchange's own spelling, which the canonical form deliberately discards) -- the
    best-effort reconstruction below (``f"{base}{quote}"``) is only used for
    round-tripping an ``Order`` through local storage for bookkeeping/comparison
    purposes. Never feed a reconstructed ``Symbol`` back into a real adapter call
    (``place_order``/``cancel_order``/...) expecting a correct ``native_symbol`` --
    always use the original ``Symbol`` instance the caller already has for that.
    """
    _, pair, market_type = canonical.split(":")
    base, quote = pair.split("/")
    return Symbol(
        base=base,
        quote=quote,
        market_type=MarketType(market_type),
        exchange=exchange,
        native_symbol=f"{base}{quote}",
    )


def upsert_order(
    conn: sqlite3.Connection,
    order: Order,
    *,
    exchange: str,
    strategy_instance_id: str | None = None,
) -> None:
    """Insert or update the durable row for ``order``, keyed by ``client_order_id``.

    Must be called after *every* submission attempt and every status-changing event,
    regardless of outcome -- including rejections, timeouts, and ambiguous/unresolved
    results (callers construct a local ``Order`` even in those cases; see
    ``execution/order_executor.py``) so "every submission result is persisted, success
    or failure" holds unconditionally rather than only on the happy path.

    ``strategy_instance_id`` is optional attribution (see
    ``strategy/MULTI_STRATEGY_DESIGN.md``): ``None`` for any caller that has not
    opted into multi-strategy support, preserving pre-existing single-strategy
    behavior exactly. Once set for a given ``client_order_id`` it is never cleared by
    a later update (the ``ON CONFLICT`` clause below uses
    ``COALESCE(orders.strategy_instance_id, excluded.strategy_instance_id)``, so a later
    re-``upsert`` passing ``None`` cannot blank out the attribution recorded earlier,
    while a row first written without attribution can still have it filled in).
    """
    conn.execute(
        """
        INSERT INTO orders (
            client_order_id, exchange_order_id, exchange, symbol_canonical, side,
            order_type, status, quantity, price, filled_quantity, average_fill_price,
            reduce_only, created_at_ms, updated_at_ms, rejection_reason, strategy_instance_id
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(client_order_id) DO UPDATE SET
            exchange_order_id = excluded.exchange_order_id,
            status = excluded.status,
            quantity = excluded.quantity,
            price = excluded.price,
            filled_quantity = excluded.filled_quantity,
            average_fill_price = excluded.average_fill_price,
            updated_at_ms = excluded.updated_at_ms,
            rejection_reason = excluded.rejection_reason,
            strategy_instance_id = COALESCE(orders.strategy_instance_id, excluded.strategy_instance_id)
        """,
        (
            order.client_order_id,
            order.exchange_order_id,
            exchange,
            order.symbol.canonical,
            order.side.value,
            order.order_type.value,
            order.status.value,
            str(order.quantity),
            str(order.price) if order.price is not None else None,
            str(order.filled_quantity),
            str(order.average_fill_price) if order.average_fill_price is not None else None,
            int(order.reduce_only),
            order.created_at.epoch_ms,
            order.updated_at.epoch_ms,
            order.rejection_reason,
            strategy_instance_id,
        ),
    )
    conn.commit()


def get_order_row(conn: sqlite3.Connection, client_order_id: str) -> dict | None:
    row = conn.execute("SELECT * FROM orders WHERE client_order_id = ?", (client_order_id,)).fetchone()
    return dict(row) if row is not None else None


def row_to_order(row: dict) -> Order:
    """Rebuild an ``Order`` from a stored row. See ``_symbol_from_canonical`` for the
    one lossy field (``native_symbol``) this round-trip cannot recover.

    Sets ``.status`` directly rather than through ``Order.transition_to`` on purpose:
    this is a pure persistence round-trip of a status that was already validated by
    ``transition_to`` once, on the write path, before being persisted -- re-validating
    it as if it were a fresh business transition from the dataclass's default ``NEW``
    would reject perfectly legitimate terminal rows (e.g. loading a ``FILLED`` order
    would appear as an illegal ``NEW -> FILLED`` "transition" if that already-filled row
    happened to be read back before any in-process transition occurred).
    """
    exchange = row["exchange"]
    symbol = _symbol_from_canonical(row["symbol_canonical"], exchange)
    order = Order(
        client_order_id=row["client_order_id"],
        symbol=symbol,
        side=OrderSide(row["side"]),
        order_type=OrderType(row["order_type"]),
        quantity=Decimal(row["quantity"]),
        price=Decimal(row["price"]) if row["price"] is not None else None,
        reduce_only=bool(row["reduce_only"]),
        exchange_order_id=row["exchange_order_id"],
        filled_quantity=Decimal(row["filled_quantity"]),
        average_fill_price=Decimal(row["average_fill_price"]) if row["average_fill_price"] is not None else None,
        created_at=Timestamp.from_ms(row["created_at_ms"]),
        updated_at=Timestamp.from_ms(row["updated_at_ms"]),
        rejection_reason=row["rejection_reason"],
    )
    order.status = type(order.status)(row["status"])
    return order


def insert_trade(
    conn: sqlite3.Connection,
    trade: Trade,
    *,
    exchange: str,
    strategy_instance_id: str | None = None,
) -> bool:
    """Insert a fill row. Returns ``True`` if newly inserted, ``False`` if a row with
    the same ``trade_id`` already existed (idempotent no-op, not an error).

    Uses ``INSERT OR IGNORE`` keyed on the ``UNIQUE trade_id`` column so recording the
    same fill twice -- e.g. because ``execute()``'s poll loop re-observed a
    ``filled_quantity`` it already recorded a trade for -- is a safe no-op rather than
    a duplicated ledger entry or a crash.

    ``strategy_instance_id`` is optional attribution, same convention as
    ``upsert_order`` -- see ``strategy/MULTI_STRATEGY_DESIGN.md``.
    """
    cur = conn.execute(
        """
        INSERT OR IGNORE INTO trades (
            trade_id, client_order_id, exchange_order_id, exchange, symbol_canonical,
            side, price, quantity, fee, fee_asset, is_maker, timestamp_ms, strategy_instance_id
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        """,
        (
            trade.trade_id,
            trade.client_order_id,
            trade.exchange_order_id,
            exchange,
            trade.symbol.canonical,
            trade.side.value,
            str(trade.price),
            str(trade.quantity),
            str(trade.fee),
            trade.fee_asset,
            int(trade.is_maker),
            trade.timestamp.epoch_ms,
            strategy_instance_id,
        ),
    )
    conn.commit()
    return cur.rowcount > 0


def list_open_order_rows(conn: sqlite3.Connection, *, exchange: str) -> list[dict]:
    rows = conn.execute(
        "SELECT * FROM orders WHERE exchange = ? AND status IN ('NEW', 'PARTIALLY_FILLED')",
        (exchange,),
    ).fetchall()
    return [dict(r) for r in rows]


def upsert_account_snapshot(
    conn: sqlite3.Connection,
    *,
    exchange: str,
    at_ms: int,
    balances: list[Balance],
    positions: list[Position],
) -> None:
    conn.execute(
        """
        INSERT INTO account_snapshots (exchange, snapshot_at_ms, balances_json, positions_json)
        VALUES (?, ?, ?, ?)
        ON CONFLICT(exchange, snapshot_at_ms) DO UPDATE SET
            balances_json = excluded.balances_json, positions_json = excluded.positions_json
        """,
        (
            exchange,
            at_ms,
            json.dumps([{"asset": b.asset, "free": str(b.free), "locked": str(b.locked)} for b in balances]),
            json.dumps(
                [
                    {
                        # Flat symbol_canonical kept for legacy readers; the flattened
                        # Symbol fields + entry_price/unrealized_pnl are required by
                        # web_dashboard's position/performance curves.
                        "symbol_canonical": p.symbol.canonical,
                        "exchange": p.symbol.exchange,
                        "base": p.symbol.base,
                        "quote": p.symbol.quote,
                        "market_type": p.symbol.market_type.value,
                        "native_symbol": p.symbol.native_symbol,
                        "side": p.side.value,
                        "quantity": str(p.quantity),
                        "entry_price": str(p.entry_price),
                        "unrealized_pnl": str(p.unrealized_pnl),
                        "realized_pnl": str(p.realized_pnl),
                        "leverage": str(p.leverage) if p.leverage is not None else None,
                        "margin_mode": p.margin_mode.value if p.margin_mode else None,
                        "liquidation_price": str(p.liquidation_price) if p.liquidation_price is not None else None,
                        "unrealized_funding": str(p.unrealized_funding) if p.unrealized_funding is not None else None,
                        "updated_at_ms": p.updated_at.epoch_ms,
                    }
                    for p in positions
                ]
            ),
        ),
    )
    conn.commit()


def get_latest_account_snapshot(conn: sqlite3.Connection, *, exchange: str) -> dict | None:
    row = conn.execute(
        "SELECT * FROM account_snapshots WHERE exchange = ? ORDER BY snapshot_at_ms DESC LIMIT 1",
        (exchange,),
    ).fetchone()
    if row is None:
        return None
    d = dict(row)
    d["balances_json"] = json.loads(d["balances_json"])
    d["positions_json"] = json.loads(d["positions_json"])
    return d


def get_config(conn: sqlite3.Connection, key: str) -> dict | None:
    row = conn.execute("SELECT value_json FROM config WHERE key = ?", (key,)).fetchone()
    return json.loads(row["value_json"]) if row is not None else None


def set_config(conn: sqlite3.Connection, key: str, value: dict) -> None:
    conn.execute(
        "INSERT INTO config(key, value_json) VALUES (?, ?) "
        "ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        (key, json.dumps(value, default=str)),
    )
    conn.commit()


def append_reconciliation_log(
    conn: sqlite3.Connection,
    *,
    exchange: str,
    at_ms: int,
    discrepancies: list[dict],
    triggered_halt: bool,
) -> int:
    cur = conn.execute(
        "INSERT INTO reconciliation_log (exchange, at_ms, discrepancies_json, discrepancy_count, triggered_halt) "
        "VALUES (?, ?, ?, ?, ?)",
        (exchange, at_ms, json.dumps(discrepancies, default=str), len(discrepancies), int(triggered_halt)),
    )
    conn.commit()
    return int(cur.lastrowid)


def list_reconciliation_log(conn: sqlite3.Connection, *, limit: int = 50) -> list[dict]:
    rows = conn.execute("SELECT * FROM reconciliation_log ORDER BY id DESC LIMIT ?", (limit,)).fetchall()
    out = []
    for r in rows:
        d = dict(r)
        d["discrepancies_json"] = json.loads(d["discrepancies_json"])
        out.append(d)
    return out


# ---------------------------------------------------------------------------
# strategy_instances: the multi-strategy capital-allocation registry (see
# strategy/allocation.py and strategy/MULTI_STRATEGY_DESIGN.md). Every function below
# is a thin, direct mapping to/from strategy.allocation.StrategyInstance -- no business
# rule (e.g. "does this allocation fit under the account cap") lives here; that is
# strategy.allocation.validate_allocation_sum's job, called by the caller BEFORE
# upsert_strategy_instance ever runs, same separation ``execution/order_executor.py``
# keeps between "persist" and "decide".
# ---------------------------------------------------------------------------


def upsert_strategy_instance(conn: sqlite3.Connection, instance) -> None:
    """Insert or fully replace the row for ``instance`` (a
    ``strategy.allocation.StrategyInstance``), keyed by ``instance_id``.

    This is the low-level persistence step only -- callers (e.g.
    ``web_dashboard/backend/allocation_service.py``) MUST run
    ``strategy.allocation.validate_allocation_sum`` against every OTHER instance's
    current allocation before calling this, exactly once, inside the same
    preview/confirm safety gate every other dashboard write already uses. This
    function itself does not re-validate the sum -- it has no visibility into "every
    other instance" beyond what the caller already queried.
    """
    row = instance.to_row()
    conn.execute(
        """
        INSERT INTO strategy_instances (
            instance_id, strategy_name, exchange, symbols_json, params_json,
            notional_allocation, enabled, created_at_ms, updated_at_ms
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(instance_id) DO UPDATE SET
            strategy_name = excluded.strategy_name,
            exchange = excluded.exchange,
            symbols_json = excluded.symbols_json,
            params_json = excluded.params_json,
            notional_allocation = excluded.notional_allocation,
            enabled = excluded.enabled,
            updated_at_ms = excluded.updated_at_ms
        """,
        (
            row["instance_id"],
            row["strategy_name"],
            row["exchange"],
            json.dumps(row["symbols"]),
            json.dumps(row["params"]),
            row["notional_allocation"],
            int(row["enabled"]),
            row["created_at_ms"],
            row["updated_at_ms"],
        ),
    )
    conn.commit()


def _strategy_instance_row_to_dict(row: sqlite3.Row) -> dict:
    d = dict(row)
    d["symbols"] = json.loads(d.pop("symbols_json"))
    d["params"] = json.loads(d.pop("params_json"))
    return d


def get_strategy_instance_row(conn: sqlite3.Connection, instance_id: str) -> dict | None:
    row = conn.execute("SELECT * FROM strategy_instances WHERE instance_id = ?", (instance_id,)).fetchone()
    return _strategy_instance_row_to_dict(row) if row is not None else None


def list_strategy_instance_rows(conn: sqlite3.Connection, *, exchange: str | None = None, enabled_only: bool = False) -> list[dict]:
    query = "SELECT * FROM strategy_instances"
    clauses = []
    params: list = []
    if exchange is not None:
        clauses.append("exchange = ?")
        params.append(exchange)
    if enabled_only:
        clauses.append("enabled = 1")
    if clauses:
        query += " WHERE " + " AND ".join(clauses)
    query += " ORDER BY instance_id ASC"
    rows = conn.execute(query, params).fetchall()
    return [_strategy_instance_row_to_dict(r) for r in rows]


def sum_allocated_notional(
    conn: sqlite3.Connection, *, exchange: str | None = None, exclude_instance_id: str | None = None
) -> "Decimal":
    """Sum of ``notional_allocation`` across every *enabled* instance (optionally
    scoped to one exchange), excluding one instance (used when re-validating an
    update to that instance's own allocation). Matches
    ``strategy.allocation.total_allocated``'s semantics exactly, computed directly
    from the persisted rows rather than requiring the caller to first load every row
    into ``StrategyInstance`` objects.
    """
    rows = list_strategy_instance_rows(conn, exchange=exchange, enabled_only=True)
    total = Decimal("0")
    for row in rows:
        if row["instance_id"] == exclude_instance_id:
            continue
        total += Decimal(str(row["notional_allocation"]))
    return total


def list_orders_by_instance(conn: sqlite3.Connection, *, strategy_instance_id: str, limit: int = 500) -> list[dict]:
    """Every order row attributed to one strategy instance -- the read side of the
    attribution ``upsert_order(..., strategy_instance_id=...)`` writes. Used by the
    dashboard's per-instance position/PnL views (see
    ``web_dashboard/backend/allocation_service.py``), since ``account_snapshots`` has
    no per-strategy breakdown (see that table's own module docstring) -- orders/trades
    are the only place such a breakdown can be reconstructed from today."""
    rows = conn.execute(
        "SELECT * FROM orders WHERE strategy_instance_id = ? ORDER BY updated_at_ms DESC LIMIT ?",
        (strategy_instance_id, limit),
    ).fetchall()
    return [dict(r) for r in rows]


def list_trades_by_instance(conn: sqlite3.Connection, *, strategy_instance_id: str, limit: int = 500) -> list[dict]:
    rows = conn.execute(
        "SELECT * FROM trades WHERE strategy_instance_id = ? ORDER BY timestamp_ms DESC LIMIT ?",
        (strategy_instance_id, limit),
    ).fetchall()
    return [dict(r) for r in rows]
