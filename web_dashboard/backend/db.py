"""SQLite data access for the web dashboard.

Uses the standard-library ``sqlite3`` module directly against the *same*
database file and table layout ``storage.sqlite_models`` (SQLAlchemy)
defines, rather than importing SQLAlchemy itself here. This is a
deliberate, narrow choice: it lets the dashboard process run with one
fewer heavyweight dependency wired at import time, and — as a side
benefit documented in ``web_dashboard/README.md`` — lets this module's
behavior be unit-tested directly with a throwaway file/``:memory:`` SQLite
database in any Python environment, including ones where SQLAlchemy isn't
installed. The column layout below is kept in lock-step with
``storage/sqlite_models.py`` / ``storage/alembic/versions/*.py`` — if that
schema changes, this file's ``CREATE TABLE`` statements and row-mapping
dicts must change with it.

Nothing in this module reuses or redefines ``core.order.Order`` /
``core.position.Position`` /``core.balance.Balance`` — those dataclasses
are reused directly, elsewhere, in ``services.py``'s in-memory business
logic (wrapping ``exchange_interface`` calls); this module only moves
*rows* in and out of SQLite, by column name, matching the ORM schema.
"""
from __future__ import annotations

import json
import sqlite3
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path


def ensure_schema(conn: sqlite3.Connection) -> None:
    """Create every table this module needs if it doesn't already exist.

    Safe to call against a database that alembic has already migrated
    (``CREATE TABLE IF NOT EXISTS`` is a no-op then) and equally safe
    against a fresh/empty database (e.g. in tests, or a first local run
    before anyone has run ``alembic upgrade head``) -- the dashboard must
    not silently fail to start just because migrations haven't been run
    yet, but production deployments should still run the real alembic
    migrations (``storage/alembic/versions/0001_initial.py`` and
    ``0002_web_dashboard_audit_log.py``) as the source of truth for schema.
    """
    conn.executescript(
        """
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
            , strategy_instance_id TEXT
        );
        CREATE INDEX IF NOT EXISTS ix_orders_symbol_canonical ON orders(symbol_canonical);
        CREATE INDEX IF NOT EXISTS ix_orders_status ON orders(status);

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
            is_maker INTEGER NOT NULL
            , strategy_instance_id TEXT,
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

        CREATE TABLE IF NOT EXISTS web_dashboard_audit_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp_ms INTEGER NOT NULL,
            request_id TEXT NOT NULL,
            actor TEXT NOT NULL,
            action_type TEXT NOT NULL,
            step TEXT NOT NULL,
            request_json TEXT NOT NULL,
            risk_result_json TEXT,
            execution_result_json TEXT
        );
        CREATE INDEX IF NOT EXISTS ix_wdal_timestamp_ms ON web_dashboard_audit_log(timestamp_ms);
        CREATE INDEX IF NOT EXISTS ix_wdal_request_id ON web_dashboard_audit_log(request_id);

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
        CREATE INDEX IF NOT EXISTS ix_wdal_action_type ON web_dashboard_audit_log(action_type);

        CREATE TABLE IF NOT EXISTS web_dashboard_consumed_tokens (
            nonce TEXT PRIMARY KEY,
            consumed_at_ms INTEGER NOT NULL
        );
        """
    )
    conn.commit()


@contextmanager
def connect(sqlite_path: Path | str, *, check_same_thread: bool = True) -> Iterator[sqlite3.Connection]:
    """Open a connection with row access by column name, schema ensured, WAL enabled.

    WAL is set via ``PRAGMA journal_mode=WAL`` immediately after connecting, on
    EVERY call to this function -- not "once, somewhere at startup" -- because
    this function is the only place in this module that creates a connection, and
    ``journal_mode`` is otherwise a per-connection-session setting the way
    ``sqlite3`` exposes it here. In practice ``journal_mode=WAL`` is also persisted
    in the database file's header once successfully set, so a later connection
    opened against the same already-WAL file would report ``wal`` even without
    re-issuing the PRAGMA -- confirmed directly against a real file-backed SQLite
    database while building this fix (see ``observability/REALTIME_ANALYSIS.md``
    §"修复后对比"). This function still re-issues it on every connect anyway: it is
    a cheap no-op once WAL is already active, and it is the only thing that makes
    WAL take effect at all on a brand-new/just-deleted database file. For a
    ``:memory:`` database the PRAGMA is a harmless no-op that reports back
    ``memory`` (WAL has no meaning without a backing file); this module never
    passes ``:memory:`` here today, but the call is safe either way.

    ``check_same_thread=False`` is for callers that hand one connection across
    threads but never use it concurrently -- e.g. the FastAPI per-request
    dependency in ``routes.get_conn``, which is opened/closed in a threadpool
    worker while ``async def`` endpoints use it on the event-loop thread.
    """
    path = Path(sqlite_path)
    path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(path), check_same_thread=check_same_thread)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.row_factory = sqlite3.Row
    try:
        ensure_schema(conn)
        yield conn
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# config table (generic key/value JSON) -- dashboard risk limits & strategy
# parameter persistence live here, reusing the existing table rather than
# inventing a new one.
# ---------------------------------------------------------------------------


def get_config(conn: sqlite3.Connection, key: str) -> dict | None:
    row = conn.execute("SELECT value_json FROM config WHERE key = ?", (key,)).fetchone()
    if row is None:
        return None
    return json.loads(row["value_json"])


def set_config(conn: sqlite3.Connection, key: str, value: dict) -> None:
    conn.execute(
        "INSERT INTO config(key, value_json) VALUES (?, ?) "
        "ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        (key, json.dumps(value, default=str)),
    )
    conn.commit()


# ---------------------------------------------------------------------------
# audit log
# ---------------------------------------------------------------------------


def append_audit_log(
    conn: sqlite3.Connection,
    *,
    request_id: str,
    actor: str,
    action_type: str,
    step: str,
    request_payload: dict,
    risk_result: dict | None = None,
    execution_result: dict | None = None,
    timestamp_ms: int | None = None,
) -> int:
    """Append one immutable audit row. Returns the new row's id.

    Called once per step (request / risk_check / execution) as each step
    happens, per the product requirement -- never batched into a single
    row after the fact, so a crash mid-operation still leaves a partial,
    honest trail instead of no trail at all.
    """
    ts = timestamp_ms if timestamp_ms is not None else int(time.time() * 1000)
    cur = conn.execute(
        """
        INSERT INTO web_dashboard_audit_log
            (timestamp_ms, request_id, actor, action_type, step,
             request_json, risk_result_json, execution_result_json)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        """,
        (
            ts,
            request_id,
            actor,
            action_type,
            step,
            json.dumps(request_payload, default=str),
            json.dumps(risk_result, default=str) if risk_result is not None else None,
            json.dumps(execution_result, default=str) if execution_result is not None else None,
        ),
    )
    conn.commit()
    return int(cur.lastrowid)


def list_audit_log(conn: sqlite3.Connection, *, limit: int = 100, request_id: str | None = None) -> list[dict]:
    if request_id is not None:
        rows = conn.execute(
            "SELECT * FROM web_dashboard_audit_log WHERE request_id = ? ORDER BY id ASC",
            (request_id,),
        ).fetchall()
    else:
        rows = conn.execute(
            "SELECT * FROM web_dashboard_audit_log ORDER BY id DESC LIMIT ?",
            (limit,),
        ).fetchall()
    out = []
    for row in rows:
        d = dict(row)
        for field in ("request_json", "risk_result_json", "execution_result_json"):
            if d.get(field):
                d[field] = json.loads(d[field])
        out.append(d)
    return out


# ---------------------------------------------------------------------------
# single-use token nonce tracking -- security.py proves a token is
# authentic/unexpired/matches the payload, but NOT that it hasn't already
# been spent once. That enforcement lives here, backed by the nonce's
# PRIMARY KEY uniqueness constraint (a second insert of the same nonce
# raises sqlite3.IntegrityError).
# ---------------------------------------------------------------------------


class TokenAlreadyConsumedError(Exception):
    pass


def consume_token_nonce(conn: sqlite3.Connection, nonce: str, *, timestamp_ms: int | None = None) -> None:
    ts = timestamp_ms if timestamp_ms is not None else int(time.time() * 1000)
    try:
        conn.execute(
            "INSERT INTO web_dashboard_consumed_tokens(nonce, consumed_at_ms) VALUES (?, ?)",
            (nonce, ts),
        )
        conn.commit()
    except sqlite3.IntegrityError as exc:
        raise TokenAlreadyConsumedError(f"token nonce {nonce!r} 已被使用过一次，拒绝重复提交") from exc


# ---------------------------------------------------------------------------
# read-only dashboard queries
# ---------------------------------------------------------------------------


def list_account_snapshots(conn: sqlite3.Connection, *, exchange: str | None = None, limit: int = 500) -> list[dict]:
    if exchange is not None:
        rows = conn.execute(
            "SELECT * FROM account_snapshots WHERE exchange = ? ORDER BY snapshot_at_ms ASC LIMIT ?",
            (exchange, limit),
        ).fetchall()
    else:
        rows = conn.execute(
            "SELECT * FROM account_snapshots ORDER BY snapshot_at_ms ASC LIMIT ?",
            (limit,),
        ).fetchall()
    out = []
    for row in rows:
        d = dict(row)
        d["balances_json"] = json.loads(d["balances_json"])
        d["positions_json"] = json.loads(d["positions_json"])
        out.append(d)
    return out


def list_orders(conn: sqlite3.Connection, *, limit: int = 100) -> list[dict]:
    rows = conn.execute(
        "SELECT * FROM orders ORDER BY updated_at_ms DESC LIMIT ?",
        (limit,),
    ).fetchall()
    return [dict(row) for row in rows]


def list_trades(conn: sqlite3.Connection, *, limit: int = 100) -> list[dict]:
    rows = conn.execute(
        "SELECT * FROM trades ORDER BY timestamp_ms DESC LIMIT ?",
        (limit,),
    ).fetchall()
    return [dict(row) for row in rows]
