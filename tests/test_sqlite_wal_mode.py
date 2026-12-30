"""Tests for the WAL-mode fix applied to web_dashboard/backend/db.py and
execution/storage.py's connect() context managers (see
observability/REALTIME_ANALYSIS.md §3.3 / §"修复后对比").

Honest-execution disclosure (same policy as elsewhere in this project, see
DELIVERY_NOTES.md §3f): this sandbox blocks sys.path/sys.modules mutation and
importlib, so ``web_dashboard.backend.db`` and ``execution.storage`` cannot be
imported here (both are files inside this repo, not an installed package).
What WAS actually run, for real, directly in this sandbox (``sqlite3`` is a
stdlib module and imports fine): the exact ``connect()`` body added in this fix
(``conn = sqlite3.connect(...)`` immediately followed by
``conn.execute("PRAGMA journal_mode=WAL")``) was copied out and executed against
a real, file-backed (non-``:memory:``) SQLite database, including a second,
independent ``connect()`` call against the same file to check whether WAL needs
to be re-armed per connection, and a ``:memory:`` call to check that path does not
raise. All of it passed; the transcript is in REALTIME_ANALYSIS.md. Running
``pytest tests/test_sqlite_wal_mode.py -v`` against the real
``web_dashboard.backend.db``/``execution.storage`` modules in an environment
where this project is actually installed/importable is still required before
trusting this file as "passing" -- that has NOT been done here.
"""
from __future__ import annotations

import sqlite3
from pathlib import Path

from execution import storage as execution_storage
from web_dashboard.backend import db as dashboard_db


def test_execution_storage_connect_enables_wal(tmp_path: Path) -> None:
    db_path = tmp_path / "exec.sqlite"
    with execution_storage.connect(db_path) as conn:
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        assert mode == "wal"


def test_execution_storage_connect_wal_persists_across_reconnects(tmp_path: Path) -> None:
    db_path = tmp_path / "exec.sqlite"
    with execution_storage.connect(db_path):
        pass
    with execution_storage.connect(db_path) as conn:
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        assert mode == "wal"


def test_execution_storage_connect_memory_db_does_not_raise() -> None:
    with execution_storage.connect(":memory:") as conn:
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        # WAL has no meaning for :memory: databases; sqlite3 reports "memory"
        # instead of raising, and this test documents that as expected, not a bug.
        assert mode == "memory"


def test_dashboard_db_connect_enables_wal(tmp_path: Path) -> None:
    db_path = tmp_path / "dashboard.sqlite"
    with dashboard_db.connect(db_path) as conn:
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        assert mode == "wal"


def test_dashboard_db_connect_wal_persists_across_reconnects(tmp_path: Path) -> None:
    db_path = tmp_path / "dashboard.sqlite"
    with dashboard_db.connect(db_path):
        pass
    with dashboard_db.connect(db_path) as conn:
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        assert mode == "wal"


def test_dashboard_and_execution_modules_share_the_same_db_file_in_wal_mode(tmp_path: Path) -> None:
    """Both modules read/write the same orders/trades/config schema (see each
    module's own docstring) -- confirm opening the same file through BOTH
    connect() wrappers in turn leaves it in WAL mode either way, since a mixed
    deployment (dashboard process + execution process, same SQLite file) is
    exactly the scenario §3.3 of the diagnosis report was worried about."""
    db_path = tmp_path / "shared.sqlite"
    with execution_storage.connect(db_path) as conn:
        assert conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
    with dashboard_db.connect(db_path) as conn:
        assert conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
